//! Local hard-delete support for persisted threads.
//!
//! Local rollout removal can be staged so callers that also own SQLite state have one logical
//! commit point. An interrupted database decision leaves its stage for tombstone recovery.

mod archive_expiry;
mod auxiliary_storage;
mod created_thread_rollback;
mod preflight;
mod recovery;
mod staging;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::DeleteStageKind;
use codex_rollout::remove_threads_name_entries;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) use recovery::DeleteRecovery;
pub(super) use recovery::recover_deletes_for_threads;
pub(super) use recovery::recover_staged_deletes;
pub(super) use crate::local::delete_thread::archive_expiry::expire_archives;
use staging::stage_thread_deletes_inner;
pub use auxiliary_storage::thread_mailbox_path;
pub(super) use created_thread_rollback::rollback_created_thread;
pub(super) use preflight::preflight_delete_thread;
use auxiliary_storage::AUXILIARY_RETIREMENT_PENDING;
use auxiliary_storage::mark_storage_retired;
use auxiliary_storage::retire_auxiliary_storage;
use auxiliary_storage::storage_retired_marker_path;
use auxiliary_storage::validate_storage_retired_marker;
use created_thread_rollback::RollbackStagingRetry;
use created_thread_rollback::check_rollback_staging_cutoff;
use preflight::checked_rollout_path;

const CUSTODY_MISSING: &str = "missing staged deletion custody";

const MAX_RECOVERY_ENTRIES: usize = 4096;

async fn require_sqlite_absent(store: &LocalThreadStore) -> ThreadStoreResult<()> {
    let path = codex_state::state_db_path(&store.config.sqlite_home);
    match tokio::fs::symlink_metadata(&path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(delete_recovery_error(error)),
        Ok(_) => Err(delete_recovery_error(
            "state database exists but is unavailable; staged files retained",
        )),
    }
}

pub(super) fn delete_recovery_error(error: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("staged thread deletion: {error}"),
    }
}

fn remove_finished_stage_path(result: std::io::Result<()>) -> ThreadStoreResult<()> {
    match result {
        // A committed owner may already have removed the now-empty stage.
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(delete_recovery_error(err)),
    }
}

#[derive(Debug)]
struct StagedRolloutFile {
    original_path: PathBuf,
    staged_path: PathBuf,
}

/// A rollback guard for one or more local thread rollout deletions.
///
/// Dropping an uncommitted guard schedules restoration of every staged rollout. Committing keeps the rollout paths
/// undiscoverable, then performs compatibility-index and recorder cleanup on a best-effort basis.
#[derive(Debug)]
pub struct StagedThreadDelete<'a> {
    store: &'a LocalThreadStore,
    thread_ids: Vec<codex_protocol::ThreadId>,
    files: StagingCustody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteDecision {
    Restore,
    AwaitDatabase,
    Committed,
}

// This guard owns every filesystem mutation, including while a blocking worker
// runs after its async caller is cancelled.
#[derive(Debug)]
struct StagedRolloutFiles {
    staged_files: Vec<StagedRolloutFile>,
    staging_dir: Option<tempfile::TempDir>,
    owner_lock: Option<std::fs::File>,
    decision: DeleteDecision,
    // Retained through rollback/commit, including detached filesystem work.
    _writer_leases: Vec<std::sync::Arc<std::fs::File>>,
    _publication_orders: Vec<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    recorder_pauses: Vec<codex_rollout::RolloutMaintenanceGuard>,
    _rollout_locks: Vec<std::fs::File>,
    retirement_pending: bool,
    _moves: Option<Arc<std::fs::File>>,
}

// Keep staging and its leases owned even if the async observer is cancelled.
// Return this wrapper from blocking workers so dropping a completed but unread
// result cannot run restoration or TempDir cleanup on an async worker.
#[derive(Debug)]
struct StagingCustody {
    files: Option<StagedRolloutFiles>,
    runtime: tokio::runtime::Handle,
}

impl StagingCustody {
    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let files = self.files.take()?;
        Some(self.runtime.spawn_blocking(move || drop(files)))
    }
}

impl Drop for StagingCustody {
    fn drop(&mut self) {
        if let Some(worker) = self.release() {
            // Dropping the observer doesn't cancel an admitted blocking task.
            drop(worker);
        }
    }
}

impl StagedThreadDelete<'_> {
    /// Check actual aliases under the held move and writer fences. A stale
    /// archive row must never authorize deletion of an active rollout.
    pub async fn verify_archived_only(&self) -> ThreadStoreResult<()> {
        let archive = tokio::fs::canonicalize(&self.store.config.codex_home)
            .await
            .map_err(delete_recovery_error)?
            .join(ARCHIVED_SESSIONS_SUBDIR);
        let files = self.files.files.as_ref()
            .ok_or_else(|| delete_recovery_error(CUSTODY_MISSING))?;
        if files.staged_files.iter().any(|file| file.original_path.parent() != Some(archive.as_path())) {
            return Err(ThreadStoreError::InvalidRequest {
                message: "thread subtree contains an active rollout".into(),
            });
        }
        Ok(())
    }

    /// Wait for restoration before reporting an explicit pre-commit failure.
    pub async fn rollback(mut self) {
        if let Some(worker) = self.files.release()
            && let Err(error) = worker.await
        {
            tracing::warn!(%error, "staged rollout rollback did not finish");
        }
    }

    /// A cancelled SQLite future may already have committed on its worker.
    /// Only an observed failure permits immediate restoration in that window.
    pub async fn database_decision<T, E>(
        &mut self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        if let Some(files) = &mut self.files.files {
            files.decision = DeleteDecision::AwaitDatabase;
        }
        let result = operation.await;
        if let Some(files) = &mut self.files.files {
            match &result {
                Ok(_) => files.record_commit(),
                Err(_) => files.decision = DeleteDecision::Restore,
            }
        }
        result
    }

    /// Finish an authoritative database deletion, or establish the batch's
    /// filesystem commit before retiring any auxiliary storage.
    pub async fn commit(mut self, database_committed: bool) -> ThreadStoreResult<()> {
        if database_committed && let Some(files) = &mut self.files.files {
            files.record_commit();
        }
        let home = self.store.config.codex_home.clone();
        let ids = self.thread_ids.clone();
        let mut custody = self.files;
        let mut committed = match tokio::task::spawn_blocking(move || {
            let Some(mut files) = custody.files.take() else {
                return Err(delete_recovery_error(CUSTODY_MISSING));
            };
            let staging = files.staging_dir.as_ref().map(|directory| directory.path().to_path_buf());
            if !database_committed && !ids.is_empty() {
                let directory = staging.as_ref().ok_or_else(|| {
                    delete_recovery_error("missing filesystem deletion stage")
                })?;
                // Recovery recognizes the renamed directory as the commit
                // witness for the whole batch. On failure, drop restores the
                // still-uncommitted files before the worker returns.
                std::fs::rename(
                    directory.join(DeleteStageKind::SqliteLess.directory_name()),
                    directory.join(DeleteStageKind::Committed.directory_name()),
                )
                .map_err(delete_recovery_error)?;
                files.record_commit();
            }
            let mut incomplete = false;
            for id in ids {
                let result = mark_storage_retired(&home, id)
                    .and_then(|()| retire_auxiliary_storage(&home, id)).and_then(|()| {
                    if let Some(directory) = &staging {
                        for kind in DeleteStageKind::ALL {
                            let pending = directory.join(kind.directory_name()).join(id.to_string()).join(AUXILIARY_RETIREMENT_PENDING);
                            match std::fs::remove_file(pending) {
                                Ok(()) => {}
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    incomplete = true;
                    tracing::warn!(%error, thread_id = %id, "committed auxiliary retirement deferred until writers close");
                }
            }
            files.retirement_pending = incomplete;
            custody.files = Some(files);
            Ok(custody)
        })
        .await
        {
            Ok(Ok(custody)) => Some(custody),
            Ok(Err(error)) => return Err(error),
            Err(error) if database_committed => {
                tracing::warn!(%error, "auxiliary retirement worker incomplete; recovery queue retained");
                None
            }
            Err(error) => return Err(delete_recovery_error(error)),
        };
        if let Err(err) = remove_threads_name_entries(
            self.store.config.codex_home.as_path(),
            &self.thread_ids,
        )
        .await
        {
            tracing::warn!(
                "failed to delete thread name index entries after committing thread deletion: {err}"
            );
        }

        {
            let mut live_recorders = self.store.live_recorders.lock().await;
            for thread_id in &self.thread_ids {
                live_recorders.remove(thread_id);
            }
        }

        let removed_projections = {
            let mut projections = self.store.projections.lock().await;
            self.thread_ids.iter().filter_map(|id| projections.remove(id)).collect::<Vec<_>>()
        };
        drop(removed_projections);
        if let Some(staging) = &mut committed
            && let Some(worker) = staging.release()
            && let Err(error) = worker.await
        {
            tracing::warn!(%error, "committed staging cleanup did not finish");
        }
        // Payload blob collection is deferred by design, so deletion does not scan
        // `rollout-payloads`; the compression worker reclaims abandoned stages.
        Ok(())
    }
}

impl StagedRolloutFiles {
    fn record_commit(&mut self) {
        self.decision = DeleteDecision::Committed;
        self.retirement_pending = true;
        // Only the commit witness or a possible rollback needs to exclude
        // moves. .owner and the thread-specific guards still own cleanup.
        self._moves.take();
    }

    fn restore(&mut self) -> bool {
        let mut retain_staging = false;
        for staged in self.staged_files.iter().rev() {
            if matches!(staged.staged_path.try_exists(), Ok(false)) {
                continue;
            }
            let restore = restore_staged_rollout(&staged.staged_path, &staged.original_path);
            if let Err(err) = restore {
                retain_staging = true;
                tracing::error!(
                    "failed to restore staged rollout `{}` to `{}`: {err}",
                    staged.staged_path.display(),
                    staged.original_path.display()
                );
            }
        }
        if retain_staging && let Some(staging_dir) = self.staging_dir.take() {
            let retained_path = staging_dir.keep();
            tracing::error!(
                "retained unrestored rollouts in `{}`",
                retained_path.display()
            );
        }
        !retain_staging
    }
}

fn restore_staged_rollout(stage: &Path, original: &Path) -> std::io::Result<()> {
    codex_rollout::restore_staged_rollout_no_replace(stage, original)
}

impl Drop for StagedRolloutFiles {
    fn drop(&mut self) {
        let restored = match self.decision {
            DeleteDecision::Restore => self.restore(),
            DeleteDecision::AwaitDatabase => {
                if let Some(directory) = self.staging_dir.take() {
                    let retained = directory.keep();
                    tracing::warn!(path = %retained.display(), "database deletion outcome pending recovery");
                }
                false
            }
            DeleteDecision::Committed => true,
        };
        if self.decision == DeleteDecision::Committed && let Some(directory) = self.staging_dir.as_ref() {
            // Keep .owner locked until the committed artifacts are gone or
            // durably left for a later owner. Only the empty shell can race a
            // recovery pass after we release .owner on Windows.
            if !self.retirement_pending {
                for kind in [DeleteStageKind::SqliteBacked, DeleteStageKind::Committed] {
                    if let Err(err) = remove_finished_stage_path(std::fs::remove_dir_all(
                        directory.path().join(kind.directory_name()),
                    )) {
                        self.retirement_pending = true;
                        tracing::warn!(%err, "committed rollout stage cleanup deferred");
                        break;
                    }
                }
            }
            if self.retirement_pending && let Some(directory) = self.staging_dir.take() {
                let retained = directory.keep();
                tracing::warn!(path = %retained.display(), "committed thread storage retirement queued for recovery");
            }
        }
        // Windows requires closing the owner file before removing the shell.
        self.owner_lock.take();
        drop(self.staging_dir.take());
        // A resumed recorder must never race restoration or reacquire its own
        // physical maintenance lock. Make this order explicit, including cancellation.
        self._rollout_locks.clear();
        self._moves.take();
        for pause in self.recorder_pauses.drain(..) {
            if self.decision == DeleteDecision::Committed {
                pause.commit();
            } else if !restored {
                pause.restore_failed();
            } else {
                drop(pause);
            }
        }
    }
}

pub(super) async fn stage_thread_deletes<'a>(
    store: &'a LocalThreadStore,
    thread_ids: &[codex_protocol::ThreadId],
) -> ThreadStoreResult<StagedThreadDelete<'a>> {
    stage_thread_deletes_inner(store, thread_ids, None).await
}
