use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;

use crate::history_gap::Failure;
use crate::history_gap::HistoryGap;
use crate::history_gap::Reference;
use crate::payload_artifact::HydratedRecord;
use crate::wire::RolloutWireFormat;
use crate::wire::decode_rollout_line;
use crate::wire::is_unwritten_tail;

use super::path;

const COMPRESSED_READER_BATCH_RECORDS: usize = 64;
const RAW_READER_STEP_BYTES: usize = 256 * 1024;
const MAX_OPEN_RETRIES: usize = 3;
const OPEN_ROLLOUT_LINE_READER_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Opens a rollout line reader that transparently handles plain `.jsonl` and `.jsonl.zst` files.
///
/// Briefly retries missing files and Windows sharing violations during representation
/// transitions so callers do not need to know which representation is on disk.
pub async fn open_rollout_line_reader(path: &Path) -> io::Result<RolloutLineReader> {
    for _ in 0..MAX_OPEN_RETRIES {
        match open_once(path).await {
            Ok(reader) => return Ok(reader),
            Err(err) if is_retryable_open_error(&err) => {
                tokio::time::sleep(OPEN_ROLLOUT_LINE_READER_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
    open_once(path).await
}

fn is_retryable_open_error(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION can occur while another handle replaces a rollout.
    // Do not retry ordinary access-denied errors such as a persistent ACL failure.
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(32)
}

/// Line-oriented rollout reader returned by [`open_rollout_line_reader`].
pub struct RolloutLineReader {
    inner: RolloutLineReaderInner,
    path: PathBuf,
    wire_format: RolloutWireFormat,
    source_revision: Option<crate::diagnostic_revision::Revision>,
    source_only: bool,
    exclude_context_replay: bool,
    enroll_payloads: bool,
    payload_versions: Option<
        std::collections::BTreeMap<PathBuf, crate::payload_artifact::PayloadDependencyVersion>,
    >,
}

enum RolloutLineReaderInner {
    Plain {
        reader: tokio::io::BufReader<tokio::fs::File>,
        partial: Vec<u8>,
    },
    Blocking(BlockingRolloutLineReader),
}

type RawRecord = (Vec<u8>, bool);

pub(crate) struct Record {
    pub(crate) reference: Option<Reference>,
    pub(crate) body: Result<HydratedRecord, Failure>,
}

impl Record {
    fn inline(line: String) -> Self {
        Self { reference: None, body: Ok(HydratedRecord::Text(line)) }
    }
}

struct BlockingRolloutLineReader {
    // The decoder only has to be Send. Exclusive get_mut access avoids locking
    // and preserves the public rollout reader's existing Sync auto-trait.
    state: std::sync::Mutex<Option<BlockingReaderState>>,
    pending: Option<tokio::task::JoinHandle<BlockingReaderState>>,
}

struct BlockingReaderState {
    reader: io::BufReader<Box<dyn io::Read + Send>>,
    partial: Vec<u8>,
    ready: VecDeque<(String, bool)>,
    eof: bool,
    error: Option<io::Error>,
}

impl BlockingReaderState {
    fn read_step(mut self) -> Self {
        use std::io::BufRead;

        let mut budget = RAW_READER_STEP_BYTES;
        // Inline records have no format-level size limit. Only one
        // unfinished record can grow across steps; don't prefetch behind it.
        while budget != 0 && self.ready.len() < COMPRESSED_READER_BATCH_RECORDS {
            let buf = match self.reader.fill_buf() {
                Ok([]) => {
                    self.eof = true;
                    if !self.partial.is_empty() {
                        let tail = decode_rollout_line(std::mem::take(&mut self.partial));
                        self.ready.push_back((tail, false));
                    }
                    break;
                }
                Ok(buf) => &buf[..buf.len().min(budget)],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.partial = Vec::new();
                    self.error = Some(error);
                    self.eof = true;
                    break;
                }
            };
            let newline = buf.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(buf.len(), |index| index + 1);
            self.partial.extend_from_slice(&buf[..count]);
            self.reader.consume(count);
            budget -= count;
            if newline.is_some() {
                let line = std::mem::take(&mut self.partial);
                let oversized = line.len() >= RAW_READER_STEP_BYTES;
                self.ready.push_back((decode_rollout_line(line), true));
                if oversized {
                    break;
                }
            }
        }
        self
    }
}

impl BlockingRolloutLineReader {
    async fn next_line(&mut self) -> io::Result<Option<(String, bool)>> {
        loop {
            let cached = self
                .state
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = cached.as_mut() {
                if let Some(record) = state.ready.pop_front() {
                    return Ok(Some(record));
                }
                if let Some(error) = state.error.take() {
                    return Err(error);
                }
                if state.eof {
                    return Ok(None);
                }
            }
            // Keep the join handle in the reader when the caller cancels this
            // particular read, so a later read can still collect the same bytes.
            let pending = match &mut self.pending {
                Some(pending) => pending,
                None => {
                    let Some(state) = cached.take() else {
                        return Ok(None);
                    };
                    // Never keep a worker waiting for the consumer: the consumer
                    // may need that same blocking pool to hydrate this batch.
                    self.pending.insert(tokio::task::spawn_blocking(move || state.read_step()))
                }
            };
            let state = pending.await;
            self.pending = None;
            *cached = Some(state.map_err(io::Error::other)?);
        }
    }
}

impl Drop for BlockingRolloutLineReader {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            // A queued step need not run; an active step finishes its byte slice.
            pending.abort();
        }
    }
}

async fn next_plain_raw_record(
    reader: &mut tokio::io::BufReader<tokio::fs::File>,
    partial: &mut Vec<u8>,
) -> io::Result<Option<RawRecord>> {
    let mut budget = RAW_READER_STEP_BYTES;
    loop {
        let buf = match reader.fill_buf().await {
            Ok(buf) => buf,
            Err(error) => {
                *partial = Vec::new();
                return Err(error);
            }
        };
        if buf.is_empty() {
            return Ok((!partial.is_empty()).then(|| (std::mem::take(partial), false)));
        }
        let buf = &buf[..buf.len().min(budget)];
        let newline = buf.iter().position(|&byte| byte == b'\n');
        let count = newline.map_or(buf.len(), |index| index + 1);
        partial.extend_from_slice(&buf[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some((std::mem::take(partial), true)));
        }
        budget -= count;
        if budget == 0 {
            tokio::task::yield_now().await;
            budget = RAW_READER_STEP_BYTES;
        }
    }
}

impl RolloutLineReader {
    pub(crate) fn exclude_context_replay(&mut self) {
        self.exclude_context_replay = true;
    }

    pub(crate) fn capture_source_revision(&mut self, source_only: bool) {
        self.source_revision = Some(Default::default());
        self.source_only = source_only;
    }
    pub(crate) fn take_source_revision(&mut self) -> Option<crate::diagnostic_revision::Revision> {
        self.source_revision.take()
    }
    pub(crate) fn capture_payload_versions(&mut self) {
        self.payload_versions = Some(Default::default());
    }

    pub(crate) fn take_payload_versions(
        &mut self,
    ) -> Vec<crate::payload_artifact::PayloadDependencyVersion> {
        self.payload_versions
            .take()
            .unwrap_or_default()
            .into_values()
            .collect()
    }

    pub(crate) fn enroll_payload_dependencies(&mut self) {
        self.enroll_payloads = true;
    }

    pub(crate) fn history_gap(
        &self,
        record: usize,
        reference: Option<Reference>,
        failure: Failure,
    ) -> Option<HistoryGap> {
        let (source_revision, index_records_read) = self.source_revision.as_ref()?.observed();
        Some(HistoryGap { record, reference, failure, source_revision, index_records_read })
    }

    /// Reads the next JSONL record from the rollout.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        match self.next_record_inner(false, None, None).await?.map(|record| record.body) {
            Some(Ok(HydratedRecord::Text(line))) => Ok(Some(line)),
            None => Ok(None),
            Some(Ok(HydratedRecord::Parsed(_))) => unreachable!("text-only rollout reader"),
            // Legacy text-only consumers count a non-JSON slot and continue.
            Some(Err(_)) => Ok(Some("invalid rollout payload record".to_owned())),
        }
    }

    pub(crate) async fn next_record(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
        ordinal: usize,
    ) -> io::Result<Option<Record>> {
        self.next_record_inner(decode_value, timing, Some(ordinal)).await
    }

    async fn next_record_inner(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
        ordinal: Option<usize>,
    ) -> io::Result<Option<Record>> {
        let line = match &mut self.inner {
            RolloutLineReaderInner::Plain { reader, partial } => next_plain_raw_record(reader, partial)
                .await
                .map(|line| line.map(|(line, terminated)| (decode_rollout_line(line), terminated))),
            RolloutLineReaderInner::Blocking(reader) => reader.next_line().await,
        }?;
        let Some((line, terminated)) = line else {
            return Ok(None);
        };
        if !terminated && is_unwritten_tail(&line) {
            return Ok(None);
        }
        if let Some(revision) = self.source_revision.as_mut() { revision.push(&line, terminated); }
        if self.source_only {
            return Ok(Some(Record::inline(line)));
        }
        self.wire_format.observe_line(&line).map_err(|error| {
            if let Some(record) = ordinal {
                let reference = Reference::from_line(&line);
                let failure = crate::history_gap::Cause::InvalidVersion.into();
                if let Some(gap) = self.history_gap(record, reference, failure) {
                    return io::Error::new(error.kind(), format!("{error}; {gap}"));
                }
            }
            error
        })?;
        if !crate::payload_artifact::may_be_reference(&line) {
            return Ok(Some(Record::inline(line)));
        }
        let replay = (self.exclude_context_replay || self.enroll_payloads)
            && crate::payload_artifact::is_context_replay_reference(&line);
        if self.exclude_context_replay && replay {
            // Return the small reference for the operational decoder to account
            // for its record slot without opening or retaining the diagnostic blob.
            return Ok(Some(Record::inline(line)));
        }
        let path = self.path.clone();
        let enroll = self.enroll_payloads;
        let capture_versions = self.payload_versions.is_some();
        let payload_sync_owner = enroll.then(|| crate::payload_artifact::PayloadSyncOwner::new(&path));
        let measure_payload = timing.is_some();
        let (dependencies, record, contribution) = tokio::task::spawn_blocking(move || {
            let mut reference = None;
            let started = (replay && measure_payload).then(std::time::Instant::now);
            let dependencies = if capture_versions {
                crate::payload_artifact::named_payload_version(&path, &line)
            } else {
                Default::default()
            };
            let mut contribution = measure_payload.then(Default::default);
            let result = if replay {
                // Append preflight never consumes a diagnostic replay body either: the
                // resumed history and append visitors discard it. Confirm the body is
                // present at its recorded size and enroll it for the durable barrier
                // without reading, hashing or parsing it. A missing or wrong-size body
                // stays an unresolved payload; full diagnostic readers still verify it.
                crate::payload_artifact::enroll_replay_reference(&path, &line, &mut reference)
                    .map(|()| HydratedRecord::Text(line))
            } else {
                crate::payload_artifact::hydrate_record(
                    &path,
                    line,
                    enroll,
                    decode_value,
                    contribution.as_mut(),
                    &mut reference,
                )
            };
            drop(payload_sync_owner);
            if let (Some(timing), Some(started)) = (contribution.as_mut(), started) {
                timing.candidates += 1;
                timing.replay_size_checked += 1;
                timing.enroll += started.elapsed();
            }
            let body = result.map_err(|error| Failure::from_io(&error));
            (dependencies, Record { reference, body }, contribution)
        })
        .await
        .map_err(io::Error::other)?;
        if let (Some(timing), Some(contribution)) = (timing, contribution) {
            timing.add(contribution);
        }
        if let Some(versions) = &mut self.payload_versions {
            for version in dependencies {
                version.record(versions);
            }
        }
        if let Err(failure) = &record.body {
            tracing::warn!(target: super::LOG_TARGET, path = %self.path.display(), %failure, "skipping unreadable rollout payload");
        }
        Ok(Some(record))
    }
}

/// Blocking open with the same bounded representation-transition retry as
/// [`open_rollout_line_reader`].
pub(crate) fn open_rollout_file_with_retry(path: &Path) -> io::Result<(PathBuf, File)> {
    let open_once = || {
        let physical = path::try_existing_rollout_path_blocking(path)?
            .unwrap_or_else(|| path.to_path_buf());
        File::open(&physical).map(|file| (physical, file))
    };
    for _ in 0..MAX_OPEN_RETRIES {
        match open_once() {
            Ok(opened) => return Ok(opened),
            Err(error) if is_retryable_open_error(&error) => {
                std::thread::sleep(OPEN_ROLLOUT_LINE_READER_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
    open_once()
}

/// Blocking metadata and dependency scans choose by physical extension.
pub(crate) fn scan_input<'a>(
    physical: &Path,
    file: impl Read + Send + 'a,
) -> io::Result<Box<dyn Read + Send + 'a>> {
    if physical.extension().is_some_and(|extension| extension == "zst") {
        Ok(Box::new(zstd::stream::read::Decoder::new(file)?))
    } else {
        Ok(Box::new(file))
    }
}

async fn open_once(path: &Path) -> io::Result<RolloutLineReader> {
    let path = path::try_existing_rollout_path(path)
        .await?
        .unwrap_or_else(|| path.to_path_buf());
    let source_path = path.clone();
    let inner = if path::is_compressed_rollout_path(path.as_path()) {
        let reader = tokio::task::spawn_blocking(move || {
            let input = File::open(path.as_path())?;
            let decoder = zstd::stream::read::Decoder::new(input)?;
            Ok::<_, io::Error>(io::BufReader::new(Box::new(decoder) as Box<dyn Read + Send>))
        })
        .await
        .map_err(io::Error::other)??;
        RolloutLineReaderInner::Blocking(BlockingRolloutLineReader {
            state: std::sync::Mutex::new(Some(BlockingReaderState {
                reader,
                partial: Vec::new(),
                ready: Default::default(),
                eof: false,
                error: None,
            })),
            pending: None,
        })
    } else {
        let file = tokio::fs::File::open(path).await?;
        RolloutLineReaderInner::Plain {
            reader: tokio::io::BufReader::new(file),
            partial: Vec::new(),
        }
    };
    Ok(RolloutLineReader {
        path: source_path,
        wire_format: Default::default(),
        source_revision: None,
        source_only: false,
        exclude_context_replay: false,
        enroll_payloads: false,
        payload_versions: None,
        inner,
    })
}
