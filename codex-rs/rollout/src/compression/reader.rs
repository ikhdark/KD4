use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;

use crate::payload_artifact::HydratedRecord;
use crate::wire::RolloutWireFormat;
use crate::wire::decode_rollout_line;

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
    error.kind() == io::ErrorKind::NotFound || (cfg!(windows) && error.raw_os_error() == Some(32))
}

/// Line-oriented rollout reader returned by [`open_rollout_line_reader`].
pub struct RolloutLineReader {
    inner: RolloutLineReaderInner,
    path: PathBuf,
    last_line_terminated: bool,
    wire_format: RolloutWireFormat,
    source_revision: Option<crate::diagnostic_revision::Revision>,
    source_only: bool,
    exclude_context_replay: bool,
    enroll_payloads: bool,
    unresolved_payloads: usize,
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
        // Historical inline records have no format-level size limit. Only one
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
    pub(crate) fn source_revision(&self) -> Option<serde_json::Value> {
        self.source_revision.as_ref().map(crate::diagnostic_revision::Revision::value)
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
    pub(crate) fn last_line_terminated(&self) -> bool {
        self.last_line_terminated
    }

    pub(crate) fn unresolved_payloads(&self) -> usize {
        self.unresolved_payloads
    }

    /// Reads the next JSONL record from the rollout.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        match self.next_record_inner(false, None).await? {
            Some(HydratedRecord::Text(line)) => Ok(Some(line)),
            None => Ok(None),
            Some(HydratedRecord::Parsed(_)) => unreachable!("text-only rollout reader"),
        }
    }

    pub(crate) async fn next_record(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
    ) -> io::Result<Option<HydratedRecord>> {
        self.next_record_inner(decode_value, timing).await
    }

    async fn next_record_inner(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
    ) -> io::Result<Option<HydratedRecord>> {
        let line = match &mut self.inner {
            RolloutLineReaderInner::Plain { reader, partial } => next_plain_raw_record(reader, partial)
                .await
                .map(|line| line.map(|(line, terminated)| (decode_rollout_line(line), terminated))),
            RolloutLineReaderInner::Blocking(reader) => reader.next_line().await,
        }?;
        let Some((line, terminated)) = line else {
            return Ok(None);
        };
        self.last_line_terminated = terminated;
        if let Some(revision) = self.source_revision.as_mut() { revision.push(&line, terminated); }
        if self.source_only {
            return Ok(Some(HydratedRecord::Text(line)));
        }
        self.wire_format.observe_line(&line)?;
        if !crate::payload_artifact::may_be_reference(&line) {
            return Ok(Some(HydratedRecord::Text(line)));
        }
        if self.exclude_context_replay
            && crate::payload_artifact::is_context_replay_reference(&line)
        {
            // Return the small reference for the operational decoder to account
            // for its record slot without opening or retaining the diagnostic blob.
            return Ok(Some(HydratedRecord::Text(line)));
        }
        if self.enroll_payloads && crate::payload_artifact::is_context_replay_reference(&line) {
            // Append preflight never consumes a diagnostic replay body either: the
            // resumed history and append visitors discard it. Confirm the body is
            // present at its recorded size and enroll it for the durable barrier
            // without reading, hashing or parsing it. A missing or wrong-size body
            // stays an unresolved payload; full diagnostic readers still verify it.
            let path = self.path.clone();
            let payload_sync_owner = crate::payload_artifact::PayloadSyncOwner::new(&path);
            let measure = timing.is_some();
            let capture_versions = self.payload_versions.is_some();
            let (line, result, elapsed, dependencies) = tokio::task::spawn_blocking(move || {
                let started = measure.then(std::time::Instant::now);
                let dependencies = if capture_versions {
                    crate::payload_artifact::named_payload_version(&path, &line)
                } else {
                    Default::default()
                };
                let result = crate::payload_artifact::enroll_replay_reference(&path, &line);
                drop(payload_sync_owner);
                (line, result, started.map(|started| started.elapsed()), dependencies)
            })
            .await
            .map_err(io::Error::other)?;
            if let Some(versions) = &mut self.payload_versions {
                for dependency in dependencies {
                    versions.entry(dependency.path.clone()).or_insert(dependency);
                }
            }
            if let Some(timing) = timing {
                timing.candidates += 1;
                timing.replay_size_checked += 1;
                if let Some(elapsed) = elapsed {
                    timing.enroll += elapsed;
                }
            }
            return match result {
                Ok(()) => Ok(Some(HydratedRecord::Text(line))),
                Err(error) => {
                    self.unresolved_payloads = self.unresolved_payloads.saturating_add(1);
                    tracing::warn!(target: super::LOG_TARGET, path = %self.path.display(), %error, "skipping unreadable rollout payload");
                    Ok(Some(HydratedRecord::Text("invalid rollout payload record".to_owned())))
                }
            };
        }
        let path = self.path.clone();
        let enroll = self.enroll_payloads;
        let capture_versions = self.payload_versions.is_some();
        let payload_sync_owner = enroll.then(|| crate::payload_artifact::PayloadSyncOwner::new(&path));
        let measure_payload = timing.is_some();
        let (version, result, contribution) = tokio::task::spawn_blocking(move || {
            let version = if capture_versions {
                crate::payload_artifact::named_payload_version(&path, &line)
            } else {
                Default::default()
            };
            let mut contribution = measure_payload.then(Default::default);
            let result = crate::payload_artifact::hydrate_record(
                &path,
                line,
                enroll,
                decode_value,
                contribution.as_mut(),
            );
            drop(payload_sync_owner);
            (version, result, contribution)
        })
        .await
        .map_err(io::Error::other)?;
        if let (Some(timing), Some(contribution)) = (timing, contribution) {
            timing.add(contribution);
        }
        if let Some(versions) = &mut self.payload_versions {
            for version in version {
                // Retain the first pre-hydration observation for repeated references:
                // replacement during replay must invalidate this projection.
                versions.entry(version.path.clone()).or_insert(version);
            }
        }
        match result {
            Ok(line) => Ok(Some(line)),
            Err(error) => {
                self.unresolved_payloads = self.unresolved_payloads.saturating_add(1);
                tracing::warn!(target: super::LOG_TARGET, path = %self.path.display(), %error, "skipping unreadable rollout payload");
                // Keep the record slot, like torn UTF-8/JSON: consumers continue
                // and the recorder counts the malformed record.
                Ok(Some(HydratedRecord::Text("invalid rollout payload record".to_owned())))
            }
        }
    }
}

/// Blocking open with the same bounded representation-transition retry as
/// [`open_rollout_line_reader`].
pub(crate) fn open_rollout_file_with_retry(path: &Path) -> io::Result<(PathBuf, File)> {
    open_rollout_file_with(path, |physical| File::open(physical))
}

fn open_rollout_file_with(
    path: &Path,
    open: impl Fn(&Path) -> io::Result<File>,
) -> io::Result<(PathBuf, File)> {
    let open_once = || {
        let physical = path::try_existing_rollout_path_blocking(path)?
            .unwrap_or_else(|| path.to_path_buf());
        open(&physical).map(|file| (physical, file))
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

/// Hydrates a selected rollout for feedback on a blocking thread. Both raw
/// records and referenced bodies are bounded before allocation. On any gap the
/// caller omits this attachment with the record-specific error, never silently
/// uploads a smaller stub-only history. The source and sidecars are read-only.
pub fn read_rollout_for_feedback(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::BufRead;
    use std::io::Read;

    let (physical, file) = open_rollout_file_with(path, |physical| {
        codex_file_system::open_regular_file_for_read(physical).map(|(file, _)| file)
    })?;
    let input: Box<dyn Read> = if path::is_compressed_rollout_path(&physical) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut reader = io::BufReader::new(input);
    let mut output = Vec::new();
    let mut record = 0_u64;
    let mut wire_format = RolloutWireFormat::default();
    loop {
        let remaining = max_bytes.saturating_sub(output.len());
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take((remaining as u64).saturating_add(1))
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(output);
        }
        record = record.saturating_add(1);
        if read > remaining {
            return Err(io::Error::other(format!(
                "rollout record {record} exceeds the remaining {remaining}-byte export budget"
            )));
        }
        let line = String::from_utf8(line)
            .map_err(|_| io::Error::other(format!("rollout record {record} has invalid UTF-8")))?;
        wire_format.observe_line(&line)?;
        let line = crate::payload_artifact::hydrate_line_bounded(&physical, line, remaining as u64)
            .map_err(|error| io::Error::other(format!("rollout record {record}: {error}")))?;
        let needs_newline = !line.ends_with('\n');
        if line.len().saturating_add(usize::from(needs_newline)) > remaining {
            return Err(io::Error::other(format!(
                "hydrated rollout record {record} exceeds the remaining {remaining}-byte export budget"
            )));
        }
        output.extend_from_slice(line.as_bytes());
        if needs_newline {
            output.push(b'\n');
        }
    }
}

async fn open_once(path: &Path) -> io::Result<RolloutLineReader> {
    let path = path::try_existing_rollout_path(path)
        .await?
        .unwrap_or_else(|| path.to_path_buf());
    let source_path = path.clone();
    if path::is_compressed_rollout_path(path.as_path()) {
        let reader = tokio::task::spawn_blocking(move || {
            let input = File::open(path.as_path())?;
            let decoder = zstd::stream::read::Decoder::new(input)?;
            Ok::<_, io::Error>(io::BufReader::new(Box::new(decoder) as Box<dyn Read + Send>))
        })
        .await
        .map_err(io::Error::other)??;
        return Ok(RolloutLineReader {
            path: source_path,
            last_line_terminated: true,
            wire_format: Default::default(),
            source_revision: None,
            source_only: false,
            exclude_context_replay: false,
            enroll_payloads: false,
            unresolved_payloads: 0,
            payload_versions: None,
            inner: RolloutLineReaderInner::Blocking(BlockingRolloutLineReader {
                state: std::sync::Mutex::new(Some(BlockingReaderState {
                    reader,
                    partial: Vec::new(),
                    ready: Default::default(),
                    eof: false,
                    error: None,
                })),
                pending: None,
            }),
        });
    }
    let file = tokio::fs::File::open(path).await?;
    Ok(RolloutLineReader {
        path: source_path,
        last_line_terminated: true,
        wire_format: Default::default(),
        source_revision: None,
        source_only: false,
        exclude_context_replay: false,
        enroll_payloads: false,
        unresolved_payloads: 0,
        payload_versions: None,
        inner: RolloutLineReaderInner::Plain {
            reader: tokio::io::BufReader::new(file),
            partial: Vec::new(),
        },
    })
}
