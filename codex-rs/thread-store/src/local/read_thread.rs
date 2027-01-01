use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::PayloadDependencyVersion;
use codex_rollout::RolloutRecorder;
use codex_state::ThreadMetadata;

use super::LocalThreadStore;
use super::rollout_path::resolve_rollout_path;
use super::thread_index::require_thread_index;
use super::thread_index::stored_thread_from_index;
use crate::ReadThreadParams;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

impl LocalThreadStore {
    /// Observe archive status using only this thread's row certificate.
    /// `None` is inconclusive: use the ordinary thread read when ready to
    /// consume this row, after earlier mutations have settled.
    pub async fn preflight_archived_status(&self, thread_id: ThreadId) -> Option<bool> {
        indexed_metadata_certified_alone(self, thread_id)
            .await
            .map(|metadata| metadata.archived_at.is_some())
    }
}

pub(super) async fn read_thread(
    store: &LocalThreadStore,
    params: ReadThreadParams,
) -> ThreadStoreResult<StoredThread> {
    read_thread_with_payload_versions(store, params, None).await
}

pub(super) async fn read_thread_with_payload_versions(
    store: &LocalThreadStore,
    params: ReadThreadParams,
    payload_versions: Option<&mut Option<Vec<PayloadDependencyVersion>>>,
) -> ThreadStoreResult<StoredThread> {
    let metadata = read_indexed_metadata(store, params.thread_id, params.include_archived).await?;
    let mut thread = stored_thread_from_index(metadata);
    if params.include_history {
        attach_history(&mut thread, payload_versions).await?;
    }
    Ok(thread)
}

pub(super) async fn read_thread_rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<Option<PathBuf>> {
    let metadata = read_indexed_metadata(store, thread_id, include_archived).await?;
    Ok(Some(codex_rollout::plain_rollout_path(
        &metadata.rollout_path,
    )))
}

// The mutation owner may seed a row for a lazy writer. Verify the target
// before materializing it; this check does not construct a query response.
pub(super) async fn validate_metadata_update_target(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<()> {
    let Some(resolved) = resolve_rollout_path(store, thread_id, include_archived, false).await? else {
        return Err(absent_thread(store, thread_id).await);
    };
    match codex_rollout::try_existing_rollout_path(&resolved.path)
        .await
        .map_err(crate::error::thread_store_io_error)?
    {
        Some(path) if rollout_identity(&path).await? == thread_id => Ok(()),
        None if store.live_recorders.lock().await.contains_key(&thread_id) => Ok(()),
        _ => Err(ThreadStoreError::ThreadNotFound { thread_id }),
    }
}

/// Why neither the index nor a readable rollout knows this thread. An unreadable rollout
/// proves no identity, but its file name says which thread the caller misses.
pub(super) async fn absent_thread(store: &LocalThreadStore, thread_id: ThreadId) -> ThreadStoreError {
    match codex_rollout::unreadable_rollout_of_thread(&store.config.codex_home, thread_id).await {
        Some(rollout) => ThreadStoreError::RolloutUnreadable(rollout),
        None => ThreadStoreError::ThreadNotFound { thread_id },
    }
}

async fn read_indexed_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<ThreadMetadata> {
    let metadata = match indexed_metadata_certified_alone(store, thread_id).await {
        Some(metadata) => Some(metadata),
        None => {
            let db = require_thread_index(store).await?;
            db.get_thread_certified(thread_id)
                .await
                .map_err(|error| ThreadStoreError::Internal {
                    message: format!("failed to read thread index for {thread_id}: {error}"),
                })?
        }
    };
    let Some(metadata) = metadata else {
        return Err(absent_thread(store, thread_id).await);
    };
    if !include_archived && metadata.archived_at.is_some() {
        return Err(ThreadStoreError::ThreadNotFound { thread_id });
    }
    Ok(metadata)
}

/// A row answers for its own thread once that thread's publications and move
/// are certified, whatever other threads still owe the index. The lease probe
/// must precede the read, exactly as full coverage orders them. Whatever this
/// cannot establish, absence and its own failures included, is left to full
/// coverage.
async fn indexed_metadata_certified_alone(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> Option<ThreadMetadata> {
    let db = store.state_db().await?;
    codex_rollout::state_integration::flag_abandoned_rollout_publications_of(
        &db,
        &store.config.codex_home,
        thread_id,
    )
    .await
    .ok()?;
    db.get_thread_certified_alone(thread_id).await.ok().flatten()
}

pub(super) async fn read_thread_by_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
    include_archived: bool,
    include_history: bool,
) -> ThreadStoreResult<StoredThread> {
    let path = resolve_requested_rollout_path(store, rollout_path).await?;
    let metadata = indexed_metadata_at_path(store, &path, include_archived).await?;
    let mut thread = stored_thread_from_index(metadata);
    if include_history {
        attach_history(&mut thread, None).await?;
    }
    Ok(thread)
}

pub(super) async fn thread_id_at_rollout_path(
    store: &LocalThreadStore,
    rollout_path: PathBuf,
) -> ThreadStoreResult<ThreadId> {
    let resolved = resolve_requested_rollout_path(store, rollout_path).await;
    match resolved {
        Ok(path) => match indexed_metadata_at_path(store, &path, true).await {
            Ok(metadata) => Ok(metadata.id),
            Err(ThreadStoreError::ThreadNotFound { thread_id })
                if store.live_recorders.lock().await.contains_key(&thread_id) => Ok(thread_id),
            Err(error) => Err(error),
        },
        Err(ThreadStoreError::RolloutNotMaterialized { path, reason }) => {
            // Queue admission may identify a deferred file by its exact writer
            // path. Only the handler may materialize it and verify the header.
            let logical = |path: &Path| {
                codex_utils_absolute_path::normalize_for_native_workdir(
                    codex_rollout::plain_rollout_path(path),
                )
            };
            let requested = logical(&path);
            store.live_recorders.lock().await.iter()
                .find_map(|(id, entry)| (logical(entry.recorder.rollout_path()) == requested).then_some(*id))
                .ok_or(ThreadStoreError::RolloutNotMaterialized { path, reason })
        }
        Err(error) => Err(error),
    }
}

async fn rollout_identity(path: &Path) -> ThreadStoreResult<ThreadId> {
    codex_rollout::verified_rollout_thread_id(path)
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: format!(
                "failed to verify rollout identity {}: {error}",
                path.display()
            ),
        })
}

async fn indexed_metadata_at_path(
    store: &LocalThreadStore,
    path: &Path,
    include_archived: bool,
) -> ThreadStoreResult<ThreadMetadata> {
    let id = rollout_identity(path).await?;
    let metadata = read_indexed_metadata(store, id, include_archived).await?;
    let indexed = resolve_requested_rollout_path(store, metadata.rollout_path.clone()).await?;
    if indexed != path {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("rollout path is not the indexed location for thread {id}"),
        });
    }
    Ok(metadata)
}

async fn resolve_requested_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
) -> ThreadStoreResult<std::path::PathBuf> {
    let path = if rollout_path.is_relative() {
        store.config.codex_home.join(rollout_path)
    } else {
        rollout_path
    };
    let requested_error = match tokio::fs::metadata(path.as_path()).await {
        Ok(metadata) if metadata.is_dir() => {
            return Err(ThreadStoreError::RolloutNotMaterialized {
                path,
                reason: "path is a directory".to_string(),
            });
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(ThreadStoreError::RolloutNotMaterialized {
                path,
                reason: "path is not a file".to_string(),
            });
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Some(error),
        _ => None,
    };
    let mut retries = 3;
    loop {
        let Some(resolved_path) = codex_rollout::try_existing_rollout_path(path.as_path())
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("failed to resolve rollout path {}: {error}", path.display()),
            })?
        else {
            if let Some(error) = requested_error {
                return Err(ThreadStoreError::Internal {
                    message: format!("failed to examine rollout path {}: {error}", path.display()),
                });
            }
            return Err(ThreadStoreError::RolloutNotMaterialized {
                path,
                reason: "file does not exist".to_string(),
            });
        };
        match tokio::fs::canonicalize(resolved_path.as_path()).await {
            Ok(path) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && retries > 0 => {
                // Compression/materialization can replace the physical spelling after lookup.
                // Resolve the logical rollout again instead of retrying the vanished file.
                retries -= 1;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ThreadStoreError::RolloutNotMaterialized {
                    path: resolved_path,
                    reason: err.to_string(),
                });
            }
            Err(error) => {
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "failed to canonicalize rollout path {}: {error}",
                        resolved_path.display(),
                    ),
                });
            }
        }
    }
}

async fn attach_history(
    thread: &mut StoredThread,
    payload_versions: Option<&mut Option<Vec<PayloadDependencyVersion>>>,
) -> ThreadStoreResult<()> {
    let thread_id = thread.thread_id;
    let path = thread
        .rollout_path
        .as_deref()
        .ok_or_else(|| ThreadStoreError::Internal {
            message: format!("missing indexed rollout path for {thread_id}"),
        })?;
    thread.history = Some(load_history_at_known_path(thread_id, path, payload_versions).await?);
    Ok(())
}

/// History needs the canonical content and an expected identity, not the
/// metadata projection. A live recorder owns its location even before a row
/// was materialized; ordinary history reads obtain their path from SQLite.
pub(super) async fn load_history_at_known_path(
    thread_id: ThreadId,
    path: &Path,
    mut payload_versions: Option<&mut Option<Vec<PayloadDependencyVersion>>>,
) -> ThreadStoreResult<StoredThreadHistory> {
    if let Some(output) = payload_versions.as_deref_mut() {
        *output = None;
    }
    let (items, loaded_id, _, versions, diagnostic_origins) =
        RolloutRecorder::load_rollout_items_with_origins(path, payload_versions.is_some())
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => ThreadStoreError::RolloutNotMaterialized {
                    path: path.to_path_buf(),
                    reason: error.to_string(),
                },
                _ => ThreadStoreError::Internal {
                    message: format!("failed to load thread history {} for {thread_id}: {error}", path.display()),
                },
            })?;
    // An indexed rollout can lose its session metadata later. What is left of it is no
    // conversation to continue.
    if !items.iter().any(|item| matches!(item, RolloutItem::SessionMeta(_)))
        && let Some(mut rollout) = codex_rollout::unreadable_rollout(path).await
    {
        if let Err(error) = codex_rollout::ensure_rollout_source_integrity(&items) {
            rollout.cause = format!("{}; {error}", rollout.cause);
        }
        return Err(ThreadStoreError::RolloutUnreadable(rollout));
    }
    if loaded_id != Some(thread_id) {
        return Err(ThreadStoreError::Internal {
            message: format!("indexed rollout identity does not match thread {thread_id}"),
        });
    }
    if let Some(output) = payload_versions {
        *output = Some(versions);
    }
    Ok(StoredThreadHistory { thread_id, items, diagnostic_origins })
}
