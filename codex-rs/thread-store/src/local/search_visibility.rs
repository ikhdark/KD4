use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::SESSIONS_SUBDIR;
use codex_rollout::plain_rollout_path;
use codex_rollout::state_integration::list_search_threads_db;
use codex_rollout::try_existing_rollout_path;
use codex_rollout::verified_rollout_thread_id;
use codex_state::StateRuntime;
use codex_state::ThreadMetadata;
use codex_utils_absolute_path::normalize_for_native_workdir;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) fn search_collection(codex_home: &Path, archived: bool) -> ThreadStoreResult<PathBuf> {
    let collection = codex_home.join(if archived {
        ARCHIVED_SESSIONS_SUBDIR
    } else {
        SESSIONS_SUBDIR
    });
    std::path::absolute(&collection)
        .map(normalize_for_native_workdir)
        .map_err(|error| rollout_error(&collection, error))
}

pub(super) fn logical_search_path(path: &Path) -> ThreadStoreResult<PathBuf> {
    std::path::absolute(plain_rollout_path(path))
        .map(normalize_for_native_workdir)
        .map_err(|error| rollout_error(path, error))
}

/// Recheck catalog visibility without following a relocated member. The
/// filesystem check only validates that the cached excerpt still belongs to
/// the indexed thread and logical rollout; it never changes the returned row.
pub(super) async fn revalidate(
    runtime: &StateRuntime,
    collection: &Path,
    thread_id: ThreadId,
    original_path: &Path,
    archived: bool,
    allowed_sources: &[SessionSource],
) -> ThreadStoreResult<Option<ThreadMetadata>> {
    let page = list_search_threads_db(
        runtime,
        1,
        None,
        codex_state::SortKey::CreatedAt,
        codex_state::SortDirection::Desc,
        allowed_sources,
        archived,
        &[thread_id],
    )
    .await
    .map_err(|error| ThreadStoreError::Internal {
        message: format!("failed to recheck thread search metadata for {thread_id}: {error}"),
    })?;
    let Some(row) = page.items.into_iter().next() else {
        return Ok(None);
    };
    if logical_search_path(&row.rollout_path)? != original_path
        || content_thread_id(collection, original_path).await? != Some(thread_id)
    {
        return Ok(None);
    }
    Ok(Some(row))
}

/// Resolve only the plain/compressed representations of a known content hit.
/// A concurrently vanished file is absence; an unreadable file is not.
pub(super) async fn content_thread_id(
    collection: &Path,
    logical_path: &Path,
) -> ThreadStoreResult<Option<ThreadId>> {
    if !logical_path.starts_with(collection) {
        return Ok(None);
    }
    let current_path = || async {
        try_existing_rollout_path(logical_path)
            .await
            .map_err(|error| rollout_error(logical_path, error))
    };
    let Some(mut path) = current_path().await? else {
        return Ok(None);
    };
    let mut representation_retries = 3;
    loop {
        let identity = async {
            let canonical_path = tokio::fs::canonicalize(&path).await?;
            let canonical_collection = tokio::fs::canonicalize(collection).await?;
            if !canonical_path.starts_with(&canonical_collection) {
                return Ok(None);
            }
            verified_rollout_thread_id(&canonical_path).await.map(Some)
        }
        .await;
        match identity {
            Ok(thread_id) => return Ok(thread_id),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Missing metadata or a missing dependency is not equivalent
                // to a missing rollout. Only retry a changed representation.
                let Some(next_path) = current_path().await? else {
                    return Ok(None);
                };
                if next_path == path || representation_retries == 0 {
                    return Err(rollout_error(&path, error));
                }
                representation_retries -= 1;
                path = next_path;
            }
            Err(error) => return Err(rollout_error(&path, error)),
        }
    }
}

fn rollout_error(path: &Path, error: io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to check search rollout {}: {error}", path.display()),
    }
}
