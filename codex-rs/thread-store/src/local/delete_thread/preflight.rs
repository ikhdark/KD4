//! Owns checking that a thread's rollout files can be deleted.

use std::path::Path;
use std::path::PathBuf;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::SESSIONS_SUBDIR;

use crate::DeleteThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::delete_recovery_error;
use super::super::LocalThreadStore;
use super::super::rollout_path::matching_rollout_file_name;
use super::super::rollout_path::scoped_rollout_path;

pub(in crate::local) async fn preflight_delete_thread(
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

pub(super) fn checked_rollout_path(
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
