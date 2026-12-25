//! Locates one thread's rollout by ID through the index, then the directory tree.

mod cursor;
mod file_name;
mod header_identity;
mod inventory;

use std::io;
use std::path::Path;
use std::path::PathBuf;
use uuid::Uuid;

use super::ARCHIVED_SESSIONS_SUBDIR;
use super::SESSIONS_SUBDIR;
use super::compression;
use crate::state_integration;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionMetaLine;
pub use codex_protocol::protocol::SortDirection;
pub use codex_protocol::protocol::ThreadSortKey;
pub use cursor::Cursor;
pub use cursor::parse_cursor;
pub use file_name::rollout_date_parts;
pub use header_identity::read_session_meta_line;
pub use header_identity::verified_rollout_thread_id;
pub use inventory::ThreadRolloutInventory;
pub use inventory::find_thread_rollout_paths;
pub(crate) use file_name::parse_timestamp_uuid_from_filename;
use file_name::rollout_filename_uuid;
use header_identity::verified_rollout_identity;

async fn find_thread_path_by_id_str_in_subdir(
    codex_home: &Path,
    subdir: &str,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    // Validate UUID format early.
    if Uuid::parse_str(id_str).is_err() {
        return Ok(None);
    }

    // Prefer DB lookup, then fall back to rollout file search.
    // TODO(jif): sqlite migration phase 1
    let archived_only = match subdir {
        SESSIONS_SUBDIR => Some(false),
        ARCHIVED_SESSIONS_SUBDIR => Some(true),
        _ => None,
    };
    let thread_id = ThreadId::from_string(id_str).ok();
    let mut fallback_reason = state_db_ctx.is_none().then_some("db_unavailable");
    if let Some(state_db_ctx) = state_db_ctx
        && let Some(thread_id) = thread_id
    {
        match state_db_ctx
            .find_rollout_path_by_id(thread_id, archived_only)
            .await
        {
            Ok(Some(db_path)) => {
                if let Some(existing_db_path) =
                    compression::existing_rollout_path(db_path.as_path()).await
                {
                    match verified_rollout_identity(&existing_db_path).await {
                        Ok((id, header)) if id == thread_id => {
                            return Ok(Some((existing_db_path, header)));
                        }
                        Ok((id, _)) => {
                            tracing::error!(
                                "state db returned rollout path for thread {id_str} but file belongs to thread {}: {}",
                                id,
                                existing_db_path.display()
                            );
                            tracing::warn!(
                                "state db discrepancy during find_thread_path_by_id_str_in_subdir: mismatched_db_path"
                            );
                            codex_state::record_fallback(
                                "find_thread_path",
                                "mismatch",
                                /*telemetry_override*/ None,
                            );
                        }
                        Err(err) => {
                            tracing::debug!(
                                "state db returned rollout path for thread {id_str} that could not be verified: {}: {err}",
                                existing_db_path.display()
                            );
                        }
                    }
                } else {
                    tracing::error!(
                        "state db returned stale rollout path for thread {id_str}: {}",
                        db_path.display()
                    );
                    tracing::warn!(
                        "state db discrepancy during find_thread_path_by_id_str_in_subdir: stale_db_path"
                    );
                    codex_state::record_fallback(
                        "find_thread_path",
                        "stale_path",
                        /*telemetry_override*/ None,
                    );
                }
            }
            Ok(None) => fallback_reason = Some("missing_row"),
            Err(err) => {
                tracing::warn!(
                    "state db find_rollout_path_by_id failed during find_path_query: {err}"
                );
                fallback_reason = Some("db_error");
            }
        }
    }

    let mut root = codex_home.to_path_buf();
    root.push(subdir);
    if !tokio::fs::try_exists(&root).await? {
        return Ok(None);
    }
    let found = find_rollout_location_by_id_from_filenames(root.as_path(), id_str).await?;
    if let Some((found_path, _)) = found.as_ref() {
        tracing::debug!("state db missing rollout path for thread {id_str}");
        tracing::warn!(
            "state db discrepancy during find_thread_path_by_id_str_in_subdir: falling_back"
        );
        if let Some(reason) = fallback_reason {
            codex_state::record_fallback(
                "find_thread_path",
                reason,
                /*telemetry_override*/ None,
            );
        }
        state_integration::read_repair_rollout_path(
            state_db_ctx,
            thread_id,
            archived_only,
            found_path.as_path(),
        )
        .await;
    }

    Ok(found)
}

async fn find_rollout_location_by_id_from_filenames(
    root: &Path,
    id_str: &str,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    let Ok(target) = Uuid::parse_str(id_str) else {
        return Ok(None);
    };
    let mut stack = vec![root.to_path_buf()];
    let mut found: Option<(PathBuf, Option<SessionMetaLine>)> = None;
    while let Some(dir) = stack.pop() {
        let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        while let Some(entry) = read_dir.next_entry().await? {
            let path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(rollout_file) = compression::RolloutFile::from_path_async(path).await else {
                continue;
            };
            let Some(id) = rollout_filename_uuid(rollout_file.plain_file_name()) else {
                continue;
            };
            let path = rollout_file.into_path();
            if id == target {
                consider_rollout_location(path, target, &mut found).await;
            }
        }
    }
    Ok(found)
}

async fn consider_rollout_location(
    candidate: PathBuf,
    target: Uuid,
    found: &mut Option<(PathBuf, Option<SessionMetaLine>)>,
) {
    let Some(path) = compression::existing_rollout_path(&candidate).await else {
        return;
    };
    if let Ok((id, header)) = verified_rollout_identity(&path).await
        && id.to_string() == target.to_string()
        && found.as_ref().is_none_or(|(current, _)| path < *current)
    {
        *found = Some((path, header));
    }
}

pub async fn find_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, SESSIONS_SUBDIR, id_str, state_db_ctx)
        .await.map(|found| found.map(|(path, _)| path))
}

/// Locate an archived thread rollout file by its UUID string.
pub async fn find_archived_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, ARCHIVED_SESSIONS_SUBDIR, id_str, state_db_ctx)
        .await.map(|found| found.map(|(path, _)| path))
}
