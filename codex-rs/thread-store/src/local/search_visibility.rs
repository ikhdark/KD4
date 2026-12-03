use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::SESSIONS_SUBDIR;
use codex_rollout::plain_rollout_path;
use codex_rollout::read_session_meta_line;
use codex_rollout::try_existing_rollout_path;
use codex_rollout::try_read_thread_item_from_rollout_including_empty_preview;
use codex_rollout::verified_rollout_thread_id;
use codex_state::ThreadMetadata;
use codex_utils_absolute_path::normalize_for_native_workdir;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::types::ThreadListStoragePath;

/// Check an already discovered snapshot member without searching for relocations or matches.
pub(super) async fn revalidate(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    original_path: &Path,
    archived: bool,
    allowed_sources: &[SessionSource],
    storage_path: ThreadListStoragePath,
) -> ThreadStoreResult<Option<(PathBuf, Option<ThreadMetadata>)>> {
    let collection = store.config.codex_home.join(if archived {
        ARCHIVED_SESSIONS_SUBDIR
    } else {
        SESSIONS_SUBDIR
    });
    let collection = std::path::absolute(&collection)
        .map(normalize_for_native_workdir)
        .map_err(|error| rollout_error(&collection, error))?;
    let logical_path = std::path::absolute(plain_rollout_path(original_path))
        .map(normalize_for_native_workdir)
        .map_err(|error| rollout_error(original_path, error))?;
    if !logical_path.starts_with(&collection) {
        return Ok(None);
    }

    let mut metadata = match storage_path {
        ThreadListStoragePath::StateDb => {
            let Some(row) = current_search_row(store, thread_id, archived, allowed_sources).await?
            else {
                return Ok(None);
            };
            let indexed_path = std::path::absolute(plain_rollout_path(&row.rollout_path))
                .map(normalize_for_native_workdir)
                .map_err(|error| rollout_error(&row.rollout_path, error))?;
            if indexed_path != logical_path {
                return Ok(None);
            }
            Some(row)
        }
        ThreadListStoragePath::ScanAndRepair => None,
    };

    let current_path = || async {
        try_existing_rollout_path(&logical_path)
            .await
            .map_err(|error| rollout_error(&logical_path, error))
    };
    let Some(mut path) = current_path().await? else {
        return Ok(None);
    };
    let mut representation_retries = 3;
    loop {
        let visible = async {
            let canonical_path = tokio::fs::canonicalize(&path).await?;
            let canonical_collection = tokio::fs::canonicalize(&collection).await?;
            if !canonical_path.starts_with(&canonical_collection) {
                return Ok(false);
            }
            match storage_path {
                ThreadListStoragePath::StateDb => {
                    Ok(verified_rollout_thread_id(&canonical_path).await? == thread_id)
                }
                ThreadListStoragePath::ScanAndRepair => {
                    scan_visible(&canonical_path, thread_id, archived, allowed_sources).await
                }
            }
        }
        .await;
        match visible {
            Ok(false) => return Ok(None),
            Ok(true) => {
                if let Some(row) = metadata.as_mut() {
                    row.rollout_path = path.clone();
                }
                return Ok(Some((path, metadata)));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // NotFound can also mean missing session metadata or a missing dependency.
                // Only a vanished rollout is absence; retry a changed physical spelling.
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

async fn current_search_row(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    archived: bool,
    allowed_sources: &[SessionSource],
) -> ThreadStoreResult<Option<ThreadMetadata>> {
    let runtime = store
        .state_db()
        .await
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "state DB unavailable for thread search revalidation".to_string(),
        })?;
    let allowed_sources: Vec<String> = allowed_sources
        .iter()
        .map(|source| match serde_json::to_value(source) {
            Ok(serde_json::Value::String(source)) => source,
            Ok(source) => source.to_string(),
            Err(_) => String::new(),
        })
        .collect();
    // Reuse the search catalog's exact archived, source and preview predicates for
    // one ID, but not its path-repair layer, which can follow a moved member.
    let page = runtime
        .list_threads_for_search(
            1,
            codex_state::ThreadFilterOptions {
                project_id: None,
                archived_only: archived,
                allowed_sources: &allowed_sources,
                model_providers: None,
                cwd_filters: None,
                anchor: None,
                sort_key: codex_state::SortKey::CreatedAt,
                sort_direction: codex_state::SortDirection::Desc,
                search_term: None,
            },
            &[thread_id],
        )
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: format!("failed to recheck thread search metadata for {thread_id}: {error}"),
        })?;
    Ok(page.items.into_iter().next())
}

async fn scan_visible(
    path: &Path,
    thread_id: ThreadId,
    archived: bool,
    allowed_sources: &[SessionSource],
) -> io::Result<bool> {
    match read_session_meta_line(path).await {
        Ok(header) => {
            if header.meta.id != thread_id
                || (!allowed_sources.is_empty() && !allowed_sources.contains(&header.meta.source))
            {
                return Ok(false);
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            // A filename is not evidence of identity. Accept the reader's
            // recovered legacy identity only when backed by a readable record.
            if verified_rollout_thread_id(path).await? != thread_id {
                return Ok(false);
            }
        }
        Err(error) => return Err(error),
    }
    let Some(item) = try_read_thread_item_from_rollout_including_empty_preview(path.to_path_buf())
        .await?
    else {
        return Ok(false);
    };
    // Only ordinary active rollouts require a preview. The scan catalog also
    // admits empty archives and recovered legacy summaries without a header.
    Ok(item.thread_id == Some(thread_id)
        && (archived || item.preview.is_some() || item.source.is_none())
        && (allowed_sources.is_empty()
            || item
                .source
                .as_ref()
                .is_some_and(|source| allowed_sources.contains(source))))
}

fn rollout_error(path: &Path, error: io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to recheck search rollout {}: {error}", path.display()),
    }
}
