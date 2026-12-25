//! Resolve live, archived and Git-compatible rollouts within the configured store.

mod mutation_admission;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::find_archived_thread_path_by_id_str;
use codex_rollout::find_thread_path_by_id_str;

use super::LocalThreadStore;
use super::live_writer;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
pub(super) use mutation_admission::matching_rollout_file_name;
pub(super) use mutation_admission::scoped_rollout_path;
pub(super) use mutation_admission::scoped_rollout_path_async;

pub(super) fn rollout_lookup_error(
    thread_id: ThreadId,
    archived: bool,
    err: std::io::Error,
) -> ThreadStoreError {
    let thread_kind = if archived {
        "archived thread"
    } else {
        "thread"
    };
    ThreadStoreError::Internal {
        message: format!("failed to locate {thread_kind} id {thread_id}: {err}"),
    }
}

pub(super) fn rollout_path_is_archived(codex_home: &Path, path: &Path) -> bool {
    if path.starts_with(codex_home.join(codex_rollout::SESSIONS_SUBDIR)) {
        return false;
    }
    if path.starts_with(codex_home.join(ARCHIVED_SESSIONS_SUBDIR)) {
        return true;
    }
    // Explicit external paths (including Windows verbatim paths) use the collection
    // layout next to the rollout, never an arbitrary ancestor of the caller's home.
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.file_name() == Some(OsStr::new(ARCHIVED_SESSIONS_SUBDIR)) {
        return true;
    }
    let mut directory = parent;
    for width in [2, 2, 4] {
        let Some(name) = directory.file_name().and_then(OsStr::to_str) else {
            return false;
        };
        if name.len() != width || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let Some(parent) = directory.parent() else {
            return false;
        };
        directory = parent;
    }
    directory.file_name() == Some(OsStr::new(ARCHIVED_SESSIONS_SUBDIR))
}

/// Plain and compressed spellings are one logical rollout. Refuse to pick among several.
pub(super) fn require_single_logical_rollout(
    copies: &[PathBuf],
    conflict: impl FnOnce() -> String,
) -> ThreadStoreResult<()> {
    let logical_copies: HashSet<_> = copies
        .iter()
        .map(|path| codex_rollout::plain_rollout_path(path))
        .collect();
    if logical_copies.len() > 1 {
        return Err(ThreadStoreError::Conflict { message: conflict() });
    }
    Ok(())
}

pub(super) struct ResolvedRolloutPath {
    pub(super) path: PathBuf,
    pub(super) archived: bool,
}

/// Resolve a thread id through the live writer, active rollouts, and finally
/// archived rollouts. This is the single owner of that precedence policy.
pub(super) async fn resolve_rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    require_materialized: bool,
) -> ThreadStoreResult<Option<ResolvedRolloutPath>> {
    if let Ok(path) = live_writer::rollout_path(store, thread_id).await {
        let archived = rollout_path_is_archived(store.config.codex_home.as_path(), path.as_path());
        let materialized = !require_materialized
            || codex_rollout::existing_rollout_path(path.as_path())
                .await
                .is_some();
        if materialized && (include_archived || !archived) {
            return Ok(Some(ResolvedRolloutPath { path, archived }));
        }
    }

    let state_db_ctx = store.state_db().await;
    if let Some(path) = find_thread_path_by_id_str(
        store.config.codex_home.as_path(),
        &thread_id.to_string(),
        state_db_ctx.as_deref(),
    )
    .await
    .map_err(|err| rollout_lookup_error(thread_id, /*archived*/ false, err))?
    {
        return Ok(Some(ResolvedRolloutPath {
            path,
            archived: false,
        }));
    }

    if !include_archived {
        return Ok(None);
    }

    find_archived_thread_path_by_id_str(
        store.config.codex_home.as_path(),
        &thread_id.to_string(),
        state_db_ctx.as_deref(),
    )
    .await
    .map_err(|err| rollout_lookup_error(thread_id, /*archived*/ true, err))
    .map(|path| {
        path.map(|path| ResolvedRolloutPath {
            path,
            archived: true,
        })
    })
}
