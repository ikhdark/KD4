//! Owns the spilled replay log of a projection nobody has read yet.

use std::borrow::Cow;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::LocalThreadProjection;
use super::LocalThreadStore;
use super::SharedLocalThreadProjection;

/// A private, delete-on-close replay log for a writer that has not yet been
/// paged. It records exactly the projection's seed and acknowledged batches,
/// not the recorder's physical length (which may include uncommitted items).
pub(super) struct DeferredHistory {
    home: PathBuf,
    unspilled_seed: Option<Arc<Vec<RolloutItem>>>,
    spill: Option<ProjectionSpill>,
}

struct ProjectionSpill {
    file: File,
    seed_end: u64,
    committed_end: u64,
}

impl DeferredHistory {
    fn spill_seed(&mut self) -> io::Result<()> {
        if self.spill.is_none() {
            let mut file = tempfile::tempfile_in(&self.home)?;
            let seed_end = write_projection_spill(
                &mut file,
                0,
                self.unspilled_seed.as_deref().map_or(&[], Vec::as_slice),
            )?;
            self.spill = Some(ProjectionSpill { file, seed_end, committed_end: seed_end });
            self.unspilled_seed = None;
        }
        Ok(())
    }

    pub(super) fn append_committed(&mut self, items: &[RolloutItem]) -> io::Result<()> {
        self.spill_seed()?;
        let spill = self.spill.as_mut().ok_or_else(|| io::Error::other("missing replay log"))?;
        // A write or flush can fail after writing a partial record. Publish the
        // new bound only after the complete batch; retries overwrite that tail.
        spill.committed_end = write_projection_spill(&mut spill.file, spill.committed_end, items)?;
        Ok(())
    }

    /// The batches acknowledged since the seed, or `None` if the log has no complete record of them.
    pub(super) fn committed_since_seed(&mut self) -> io::Result<Option<Vec<RolloutItem>>> {
        let Some(spill) = &mut self.spill else {
            return Ok(None);
        };
        read_projection_spill(&mut spill.file, spill.seed_end, spill.committed_end).map(Some)
    }

    pub(super) fn materialize(&mut self) -> ThreadStoreResult<LocalThreadProjection> {
        let mut replacement = LocalThreadProjection::default();
        if let Some(spill) = &mut self.spill {
            let seed = read_projection_spill(&mut spill.file, 0, spill.seed_end)
                .map_err(projection_spill_error)?;
            replacement.initialize(Cow::Owned(seed))?;
            let committed = read_projection_spill(&mut spill.file, spill.seed_end, spill.committed_end)
                .map_err(projection_spill_error)?;
            replacement.apply_persisted_items(&committed)?;
        } else {
            let seed: &[RolloutItem] = self.unspilled_seed.as_deref().map_or(&[], Vec::as_slice);
            replacement.initialize(Cow::Borrowed(seed))?;
        }
        Ok(replacement)
    }
}

/// Encoding a seed costs about as much as decoding its rollout, and the client that opened the
/// thread waits for it. The limit is for the process: a client can open many threads at once, and
/// then each open gets what is left and always encodes on its own thread too.
static FREE_SPILL_WORKERS: AtomicUsize = AtomicUsize::new(8);
const SPILL_WINDOW_ITEMS: usize = 512;
/// Smaller batches, such as one turn's appends, are not worth a worker.
const SPILL_MIN_ITEMS_PER_WORKER: usize = 64;
/// The stack of the runtime's own threads, where this decoding otherwise runs.
const SPILL_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

struct SpillWorkers(usize);

impl SpillWorkers {
    fn take(wanted: usize) -> Self {
        let mut taken = 0;
        let _ = FREE_SPILL_WORKERS.try_update(Ordering::AcqRel, Ordering::Acquire, |free| {
            taken = wanted.min(free);
            Some(free - taken)
        });
        Self(taken)
    }
}

impl Drop for SpillWorkers {
    fn drop(&mut self) {
        FREE_SPILL_WORKERS.fetch_add(self.0, Ordering::AcqRel);
    }
}

fn encode_spill_records(items: &[RolloutItem]) -> io::Result<Vec<u8>> {
    let mut records = Vec::new();
    for item in items {
        let start = records.len();
        serde_json::to_writer(&mut records, item)?;
        // The live item may be representable in memory but not readable with
        // the canonical decoder (for example, nested JSON over its limit).
        // Keep such items on the in-memory projection path.
        let _: RolloutItem = serde_json::from_slice(&records[start..])?;
        records.push(b'\n');
    }
    Ok(records)
}

/// Encodes one window in item order.
fn encode_spill_window(items: &[RolloutItem]) -> Vec<io::Result<Vec<u8>>> {
    let workers = SpillWorkers::take((items.len() / SPILL_MIN_ITEMS_PER_WORKER).saturating_sub(1));
    let mut parts = items.chunks(items.len().div_ceil(workers.0 + 1).max(1));
    let own = parts.next().unwrap_or_default();
    std::thread::scope(|scope| {
        #[expect(clippy::needless_collect, reason = "The workers have to run while this thread encodes its own part")]
        let others = parts
            .map(|part| {
                std::thread::Builder::new()
                    .stack_size(SPILL_WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || encode_spill_records(part))
            })
            .collect::<Vec<_>>();
        let mut encoded = vec![encode_spill_records(own)];
        encoded.extend(others.into_iter().map(|worker| {
            worker?.join().unwrap_or_else(|_| {
                Err(io::Error::other("projection spill encoder panicked"))
            })
        }));
        encoded
    })
}

/// What this writer appended to the history it opened. `None` once somebody paged the thread, or
/// while an append is not settled yet: only a full read answers then.
pub(in crate::local) async fn appended_since_open(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<Option<Vec<RolloutItem>>> {
    let (_recorder, projection, operation) = super::live_entry(store, thread_id).await?;
    let mut state = Arc::clone(&projection.state).lock_owned().await;
    if state.source_error.is_some() || !state.pending_items.is_empty() {
        return Ok(None);
    }
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        match state.deferred.as_mut().map(DeferredHistory::committed_since_seed) {
            Some(Ok(items)) => items,
            Some(Err(error)) => {
                tracing::debug!(target: super::LOG_TARGET, %error, "deferred projection log is unreadable");
                None
            }
            None => None,
        }
    })
    .await
    .map_err(initialization_failed)
}

fn write_projection_spill(file: &mut File, start: u64, items: &[RolloutItem]) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start))?;
    let mut writer = BufWriter::new(file);
    // Only one window of encoded records is in memory at a time.
    for window in items.chunks(SPILL_WINDOW_ITEMS) {
        for records in encode_spill_window(window) {
            writer.write_all(&records?)?;
        }
    }
    writer.flush()?;
    writer.get_mut().stream_position()
}

fn read_projection_spill(file: &mut File, start: u64, end: u64) -> io::Result<Vec<RolloutItem>> {
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end - start));
    let mut items = Vec::new();
    let mut record = Vec::new();
    let mut remaining = end - start;
    while remaining != 0 {
        record.clear();
        let read = reader.read_until(b'\n', &mut record)?;
        if record.last() != Some(&b'\n') {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated projection replay"));
        }
        remaining -= read as u64;
        items.push(serde_json::from_slice(&record)?);
    }
    Ok(items)
}

fn projection_spill_error(error: io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to read deferred projection replay: {error}"),
    }
}

pub(in crate::local) async fn initialize_deferred(
    projection: &SharedLocalThreadProjection,
    home: PathBuf,
    history: Option<Arc<Vec<RolloutItem>>>,
) -> ThreadStoreResult<()> {
    let deferred = tokio::task::spawn_blocking(move || {
        let unspilled_seed = history.filter(|history| !history.is_empty()).map(|history| {
            let mut history = history;
            let keep = |item: &RolloutItem| !matches!(item, RolloutItem::ContextReplay { .. });
            if history.iter().all(keep) {
                history
            } else if let Some(items) = Arc::get_mut(&mut history) {
                items.retain(keep);
                history
            } else {
                Arc::new(history.iter().filter(|item| keep(item)).cloned().collect())
            }
        });
        let mut deferred = DeferredHistory { home, unspilled_seed, spill: None };
        if deferred.unspilled_seed.is_some() && let Err(error) = deferred.spill_seed() {
            // Startup remains available if the auxiliary log cannot be opened.
            tracing::debug!(target: super::LOG_TARGET, %error, "retaining deferred seed after spill failure");
        }
        deferred
    })
    .await
    .map_err(initialization_failed)?;
    let replacement = LocalThreadProjection {
        deferred: Some(deferred),
        ..Default::default()
    };
    let previous = {
        // Acquire the independent slots before publishing any of the replacement.
        let (mut source_version, mut gap_source_version, mut state) = tokio::join!(
            projection.source_version.lock(),
            projection.gap_source_version.lock(),
            projection.state.lock(),
        );

        // A new writer seed is not the snapshot authenticated by an earlier read.
        *source_version = None;
        *gap_source_version = None;
        std::mem::replace(&mut *state, replacement)
    };
    drop(previous);
    Ok(())
}

pub(super) fn initialization_failed(error: tokio::task::JoinError) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("deferred thread projection initialization failed: {error}"),
    }
}
