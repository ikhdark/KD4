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

use codex_protocol::protocol::RolloutItem;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::LocalThreadProjection;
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

fn write_projection_spill(file: &mut File, start: u64, items: &[RolloutItem]) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start))?;
    let mut writer = BufWriter::new(file);
    for item in items {
        let record = serde_json::to_vec(item)?;
        // The live item may be representable in memory but not readable with
        // the canonical decoder (for example, nested JSON over its limit).
        // Keep such items on the in-memory projection path.
        let _: RolloutItem = serde_json::from_slice(&record)?;
        writer.write_all(&record)?;
        writer.write_all(b"\n")?;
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
