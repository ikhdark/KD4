//! Local hard-delete support for persisted threads.
//!
//! Local rollout removal can be staged so callers that also own SQLite state have one logical
//! commit point. An interrupted database decision leaves its stage for tombstone recovery.

mod recovery;
mod staging;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::DeleteStageKind;
use codex_rollout::SESSIONS_SUBDIR;
use codex_rollout::remove_threads_name_entries;

use super::LocalThreadStore;
use super::rollout_path::matching_rollout_file_name;
use super::rollout_path::scoped_rollout_path;
use crate::DeleteThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) use recovery::DeleteRecovery;
pub(super) use recovery::recover_deletes_for_threads;
pub(super) use recovery::recover_staged_deletes;
pub(super) use staging::expire_archives;
use staging::stage_thread_deletes_inner;

const MAX_RECOVERY_ENTRIES: usize = 4096;

/// Receiver mail is retired under the existing per-thread storage owner.
pub fn thread_mailbox_path(home: &Path, id: codex_protocol::ThreadId) -> PathBuf {
    home.join("agent-mailbox").join(format!("{id}.json"))
}

fn auxiliary_paths(id: codex_protocol::ThreadId) -> [PathBuf; 7] {
    [
        PathBuf::from("tool-history").join(format!("{id}.json")),
        PathBuf::from("tool-history").join(format!("{id}.journal.jsonl")),
        PathBuf::from("tool-history").join(format!("{id}.attempts")),
        PathBuf::from("tool-history").join(format!("{id}.attempts-migration")),
        // Retire files from older versions even though command execution no longer writes them.
        PathBuf::from("command-execution-cache").join(format!("{id}.json")),
        PathBuf::from("code-mode-state").join(format!("{id}.json")),
        thread_mailbox_path(Path::new(""), id),
    ]
}

fn auxiliary_owners(
    home: &Path,
    id: codex_protocol::ThreadId,
) -> std::io::Result<Vec<std::fs::File>> {
    // All acquisitions are nonblocking. Stable lock files are never staged or
    // unlinked: sessions, detached cache commits and snapshot runtimes share them.
    let mut owners = Vec::new();
    for relative in [
        PathBuf::from("tool-output-residency").join(format!("{id}.lock")),
        PathBuf::from("tool-history").join(format!(".{id}.owner.lock")),
        PathBuf::from("code-mode-state").join(format!("{id}.lock")),
    ] {
        let path = home.join(relative);
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| std::io::Error::other("owner has no parent"))?,
        )?;
        let owner = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        owner.try_lock().map_err(std::io::Error::from)?;
        owners.push(owner);
    }
    Ok(owners)
}

const STORAGE_RETIRED_MARKER: &[u8] = b"KD4_THREAD_STORAGE_RETIRED_V1\n";

fn storage_retired_marker_path(home: &Path, id: codex_protocol::ThreadId) -> PathBuf {
    home.join("tool-history").join(format!("{id}.retired"))
}

fn validate_storage_retired_marker(path: &Path) -> std::io::Result<()> {
    use std::io::Read;
    let invalid_marker = || std::io::Error::other("invalid retired storage marker; files retained");
    let file = codex_rollout::open_regular_rollout_identity_file(path)?;
    if file.metadata()?.len() != STORAGE_RETIRED_MARKER.len() as u64
        || std::fs::canonicalize(path)? != path
    {
        return Err(invalid_marker());
    }
    let mut contents = Vec::new();
    file.take(STORAGE_RETIRED_MARKER.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    if contents != STORAGE_RETIRED_MARKER {
        return Err(invalid_marker());
    }
    Ok(())
}

fn mark_storage_retired(home: &Path, id: codex_protocol::ThreadId) -> std::io::Result<()> {
    let directory = home.join("tool-history");
    std::fs::create_dir_all(&directory)?;
    let home = std::fs::canonicalize(home)?;
    let path = storage_retired_marker_path(&home, id);
    let directory = home.join("tool-history");
    if std::fs::canonicalize(&directory)? != directory {
        return Err(std::io::Error::other(
            "indirect retired storage marker directory; files retained",
        ));
    }
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return validate_storage_retired_marker(&path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // Publish only complete, synced bytes. The temporary file owns cleanup
    // on failure; no path here overwrites or removes an existing marker.
    let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
    std::io::Write::write_all(staged.as_file_mut(), STORAGE_RETIRED_MARKER)?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_storage_retired_marker(&path)
        }
        Err(error) => Err(error.error),
    }
}

fn retire_auxiliary_storage(home: &Path, id: codex_protocol::ThreadId) -> std::io::Result<()> {
    let _owners = auxiliary_owners(home, id)?;
    let home = std::fs::canonicalize(home)?;
    for relative in auxiliary_paths(id) {
        let path = home.join(relative);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || std::fs::canonicalize(&path)? != path {
            return Err(std::io::Error::other("indirect auxiliary storage retained"));
        }
        std::fs::remove_file(path)?;
    }
    Ok(())
}

const AUXILIARY_RETIREMENT_PENDING: &str = ".auxiliary-retirement.pending";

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
    found_thread_ids: Vec<codex_protocol::ThreadId>,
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
    pub fn found_thread(&self, thread_id: codex_protocol::ThreadId) -> bool {
        self.found_thread_ids.contains(&thread_id)
    }

    /// Check actual aliases under the held move and writer fences. A stale
    /// archive row must never authorize deletion of an active rollout.
    pub async fn verify_archived_only(&self) -> ThreadStoreResult<()> {
        let archive = tokio::fs::canonicalize(&self.store.config.codex_home)
            .await
            .map_err(delete_recovery_error)?
            .join(ARCHIVED_SESSIONS_SUBDIR);
        let files = self.files.files.as_ref()
            .ok_or_else(|| delete_recovery_error("missing staged deletion custody"))?;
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
                return Err(delete_recovery_error("missing staged deletion custody"));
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

#[derive(Clone)]
struct RollbackStagingRetry {
    deadline: tokio::time::Instant,
    conflict_message: String,
}

fn check_rollback_staging_cutoff(retry: Option<&RollbackStagingRetry>) -> ThreadStoreResult<()> {
    if let Some(retry) = retry
        && tokio::time::Instant::now() >= retry.deadline
    {
        return Err(ThreadStoreError::Conflict {
            message: retry.conflict_message.clone(),
        });
    }
    Ok(())
}

pub(super) async fn rollback_created_thread(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    // StateRuntime may await auxiliary cleanup after its primary transaction
    // commits. Retain the staged files until the whole commit path finishes,
    // so dropping the caller cannot restore files for an already-deleted row.
    tokio::spawn(async move {
        if store.live_recorder(thread_id).await.is_ok() {
            super::live_writer::discard_thread(&store, thread_id).await?;
        }
        // Background rollout maintenance may briefly own the moves lock just
        // when startup needs to roll back an unadmitted thread. Retry only
        // pre-staging ownership conflicts, never a database commit or an
        // arbitrary persistence failure. Each failed attempt releases its
        // guards before sleeping; the existing owned task retains cleanup if
        // the request stops waiting.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut retry = None;
        let staged = loop {
            match stage_thread_deletes_inner(&store, &[thread_id], retry.clone()).await {
                Ok(staged) => break staged,
                Err(ThreadStoreError::Conflict { message }) => {
                    let retry = retry.get_or_insert(RollbackStagingRetry {
                        deadline,
                        conflict_message: message,
                    });
                    check_rollback_staging_cutoff(Some(retry))?;
                    tokio::time::sleep_until(
                        deadline.min(
                            tokio::time::Instant::now() + std::time::Duration::from_millis(25),
                        ),
                    )
                    .await;
                }
                Err(error) => return Err(error),
            }
        };
        commit_thread_delete(staged, thread_id).await
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("thread rollback persistence task failed: {err}"),
    })?
}

pub(super) async fn delete_thread(
    store: &LocalThreadStore,
    params: DeleteThreadParams,
) -> ThreadStoreResult<()> {
    let thread_id = params.thread_id;
    let staged = stage_thread_deletes(store, &[thread_id]).await?;
    if !staged.found_thread(thread_id) {
        staged.rollback().await;
        return Err(ThreadStoreError::ThreadNotFound { thread_id });
    }
    // Cancellation during staging still restores files. Once SQLite deletion
    // starts, an owned task must finish the same commit path as rollback.
    let StagedThreadDelete {
        store,
        thread_ids,
        found_thread_ids,
        files,
    } = staged;
    let store = store.clone();
    tokio::spawn(async move {
        let staged = StagedThreadDelete {
            store: &store,
            thread_ids,
            found_thread_ids,
            files,
        };
        commit_thread_delete(staged, thread_id).await
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("thread deletion persistence task failed: {err}"),
    })?
}

async fn commit_thread_delete(
    mut staged: StagedThreadDelete<'_>,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<()> {
    // Recovery already ran before staging acquired rollout-moves.lock.
    if let Some(state_db) = staged.store.state_db.as_ref()
        && let Err(err) = staged.database_decision(state_db.delete_thread(thread_id)).await
    {
        staged.rollback().await;
        return Err(ThreadStoreError::Internal {
            message: format!("failed to delete state for thread {thread_id}: {err}"),
        });
    }
    let database_committed = staged.store.state_db.is_some();
    staged.commit(database_committed).await
}

pub(super) async fn stage_thread_deletes<'a>(
    store: &'a LocalThreadStore,
    thread_ids: &[codex_protocol::ThreadId],
) -> ThreadStoreResult<StagedThreadDelete<'a>> {
    stage_thread_deletes_inner(store, thread_ids, None).await
}

pub(super) async fn preflight_delete_thread(
    store: &LocalThreadStore,
    params: DeleteThreadParams,
) -> ThreadStoreResult<()> {
    let thread_id = params.thread_id;
    // Allow the store's first-use recovery before inspecting paths. The
    // destructive staging path independently requires a complete recovery pass.
    let _ = store.state_db().await;
    let rollout_paths = rollout_paths(store, thread_id).await?;
    if rollout_paths.is_empty() && store.live_recorder(thread_id).await.is_err() {
        let indexed = match &store.state_db {
            Some(db) => db.get_thread(thread_id).await.map_err(delete_recovery_error)?.is_some(),
            None => false,
        };
        if !indexed {
            return Err(ThreadStoreError::ThreadNotFound { thread_id });
        }
    }
    let codex_home = store.config.codex_home.clone();
    tokio::task::spawn_blocking(move || {
        for rollout_path in rollout_paths {
            preflight_rollout_file(&codex_home, rollout_path.as_path(), thread_id)?;
        }
        Ok(())
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("thread deletion preflight worker failed: {err}"),
    })?
}

async fn rollout_paths(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<Vec<PathBuf>> {
    codex_rollout::find_thread_rollout_paths(&store.config.codex_home, thread_id)
        .await
        .map_err(delete_recovery_error)
}

fn preflight_rollout_file(
    codex_home: &Path,
    rollout_path: &Path,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<()> {
    let plain_path = codex_rollout::plain_rollout_path(rollout_path);
    for path in codex_rollout::rollout_files_for_deletion(&plain_path)
        .map_err(delete_recovery_error)?
    {
        let checked_path = checked_rollout_path(codex_home, path.as_path(), thread_id)?;
        if checked_path
            .try_exists()
            .map_err(|err| ThreadStoreError::Internal {
                message: format!(
                    "failed to inspect rollout file `{}` before deletion: {err}",
                    checked_path.display()
                ),
            })?
        {
            preflight_delete_access(checked_path.as_path())?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn preflight_delete_access(path: &Path) -> ThreadStoreResult<()> {
    use std::os::windows::fs::OpenOptionsExt;

    const DELETE_ACCESS: u32 = 0x0001_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;

    std::fs::OpenOptions::new()
        .access_mode(DELETE_ACCESS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
        .map(|_| ())
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("rollout file `{}` cannot be deleted: {err}", path.display()),
        })
}

#[cfg(not(windows))]
fn preflight_delete_access(path: &Path) -> ThreadStoreResult<()> {
    // Unix unlink permission belongs to the containing directory. The actual
    // staged rename remains the permission check; here verify ordinary identity.
    codex_rollout::open_regular_rollout_identity_file(path)
        .map(drop)
        .map_err(delete_recovery_error)
}

fn checked_rollout_path(
    codex_home: &Path,
    rollout_path: &Path,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<PathBuf> {
    let canonical_rollout_path =
        scoped_rollout_path(codex_home.join(SESSIONS_SUBDIR), rollout_path, "sessions")
            .or_else(|_| {
                scoped_rollout_path(
                    codex_home.join(ARCHIVED_SESSIONS_SUBDIR),
                    rollout_path,
                    "archived sessions",
                )
            })
            .or_else(|err| match rollout_path.try_exists() {
                Ok(false) => Ok(rollout_path.to_path_buf()),
                Ok(true) | Err(_) => Err(err),
            })?;
    matching_rollout_file_name(&canonical_rollout_path, thread_id, rollout_path)?;
    Ok(canonical_rollout_path)
}
