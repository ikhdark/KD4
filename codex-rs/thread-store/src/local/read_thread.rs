use chrono::DateTime;
use chrono::Utc;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::RolloutRecorder;
use codex_rollout::find_thread_name_by_id;
use codex_rollout::load_rollout_history_with_summary;
use codex_rollout::read_session_meta_line;
use codex_rollout::read_thread_item_from_rollout_including_empty_preview;
use codex_rollout::try_read_thread_item_from_rollout_including_empty_preview;
use codex_state::ThreadMetadata;

use super::LocalThreadStore;
use super::helpers::distinct_thread_metadata_title;
use super::helpers::git_info_from_parts;
use super::helpers::permission_profile_from_metadata_value;
use super::helpers::resolve_rollout_path;
use super::helpers::rollout_path_is_archived;
use super::helpers::set_thread_name_from_title;
use super::helpers::stored_thread_from_rollout_item;
use crate::ReadThreadParams;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::error::reject_paginated_history_mode;

pub(super) async fn read_thread(
    store: &LocalThreadStore,
    params: ReadThreadParams,
) -> ThreadStoreResult<StoredThread> {
    read_thread_with_payload_versions(store, params, None).await
}

pub(super) async fn read_thread_with_payload_versions(
    store: &LocalThreadStore,
    params: ReadThreadParams,
    mut payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> ThreadStoreResult<StoredThread> {
    if let Some(versions) = payload_versions.as_deref_mut() {
        *versions = None;
    }
    let thread_id = params.thread_id;
    let mut failed_hint = None;
    if let Some((metadata, header)) =
        visible_sqlite_metadata(store, thread_id, params.include_archived).await?
    {
        let rollout_path = metadata.rollout_path.clone();
        let name = sqlite_metadata_name(store, &metadata).await;
        let mut thread = stored_thread_from_resolved_sqlite_metadata(store, metadata, name, header);
        reject_paginated_history(&thread, params.include_history)?;
        let preloaded_history = if params.include_history {
            match codex_rollout::try_existing_rollout_path(&rollout_path).await {
                Ok(Some(target)) => {
                    match load_matching_history(&target, thread_id, payload_versions.as_deref_mut()).await {
                        Ok(history) => history,
                        Err(error) => {
                            failed_hint = Some((target, error));
                            None
                        }
                    }
                }
                Ok(None) => None,
                Err(error) => {
                    failed_hint = Some((rollout_path, error));
                    None
                }
            }
        } else {
            None
        };
        if params.include_history && preloaded_history.is_none() {
            // SQLite metadata can outlive a moved/recreated rollout path. Fall through to the
            // canonical path resolver when the single history read does not match this thread.
        } else {
            // A committed SQLite preview is authoritative. Rollout reconciliation,
            // not the presence of an older nonempty string, repairs stale rows.
            if let Some(history) = preloaded_history {
                thread.history = Some(history);
            }
            return Ok(thread);
        }
    }

    let summary_read = if params.include_history {
        RolloutSummaryRead::BestEffort
    } else {
        RolloutSummaryRead::ReportErrors
    };
    let path = resolve_materialized_rollout(store, thread_id, params.include_archived).await?;
    // Let relocation and representation changes reach the new target, but
    // don't decode the same failing file again.
    if let Some((failed_target, error)) = failed_hint
        && error.kind() != std::io::ErrorKind::NotFound
        && let Some(resolved_target) = codex_rollout::existing_rollout_path(&path).await
        && same_rollout_target(&failed_target, &resolved_target).await
    {
        return Err(history_load_error(&resolved_target, thread_id, error));
    }
    read_thread_from_resolved_rollout(store, params, path, payload_versions, summary_read).await
}

async fn same_rollout_target(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = tokio::join!(tokio::fs::canonicalize(a), tokio::fs::canonicalize(b));
    matches!((a, b), (Ok(a), Ok(b)) if a == b)
}

/// Returns the rollout path a summary read would report, with the same visibility and identity
/// checks, without building the summary's name, preview, and session-metadata fields.
pub(super) async fn read_thread_rollout_path(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<Option<std::path::PathBuf>> {
    if let Some((metadata, header)) = visible_sqlite_metadata(store, thread_id, include_archived).await? {
        let foreign = header.as_ref().is_some_and(|line| line.meta.id != metadata.id);
        return Ok((!foreign).then(|| codex_rollout::plain_rollout_path(&metadata.rollout_path)));
    }
    let path = resolve_materialized_rollout(store, thread_id, include_archived).await?;
    if let Ok(header) = read_session_meta_line(&path).await {
        check_rollout_visibility(store, &path, thread_id, header.meta.id, include_archived)?;
        return Ok(Some(codex_rollout::plain_rollout_path(&path)));
    }
    // Keep the recoverable legacy suffix and its diagnostics when no
    // canonical header can establish identity.
    read_thread_from_resolved_rollout(
        store,
        ReadThreadParams {
            thread_id,
            include_archived,
            include_history: false,
        },
        path,
        None,
        RolloutSummaryRead::BestEffort,
    )
    .await
    .map(|thread| thread.rollout_path)
}

pub(super) async fn read_thread_history_mode(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<ThreadHistoryMode> {
    if let Some((metadata, header)) = visible_sqlite_metadata(store, thread_id, include_archived).await? {
        return Ok(header
            .filter(|line| line.meta.id == thread_id)
            .map_or(metadata.history_mode, |line| line.meta.history_mode));
    }
    // A lazy writer can own the canonical mode before its first record exists.
    if let Some(resolved) =
        resolve_rollout_path(store, thread_id, include_archived, /*require_materialized*/ false).await?
        && codex_rollout::try_existing_rollout_path(&resolved.path)
            .await.map_err(crate::error::thread_store_io_error)?.is_none()
        && let Some(mode) = store.live_recorders.lock().await.get(&thread_id).map(|entry| entry.history_mode)
    {
        return Ok(mode);
    }
    // Preserve legacy scan and error behavior where SQLite has no visible row.
    let path = resolve_materialized_rollout(store, thread_id, include_archived).await?;
    read_thread_from_resolved_rollout(
        store,
        ReadThreadParams {
            thread_id,
            include_archived,
            include_history: false,
        },
        path,
        None,
        RolloutSummaryRead::ReportErrors,
    )
    .await
    .map(|thread| thread.history_mode)
}

/// SQLite metadata for a thread, when present and visible under `include_archived`.
async fn visible_sqlite_metadata(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<Option<(ThreadMetadata, Option<SessionMetaLine>)>> {
    let Some(mut metadata) = read_sqlite_metadata(store, thread_id).await? else {
        return Ok(None);
    };
    let header = resolve_sqlite_rollout_location(store, &mut metadata).await?;
    let visible = include_archived
        || (metadata.archived_at.is_none()
            && !rollout_path_is_archived(
                store.config.codex_home.as_path(),
                metadata.rollout_path.as_path(),
            ));
    Ok(visible.then_some((metadata, header)))
}

async fn resolve_materialized_rollout(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<std::path::PathBuf> {
    resolve_rollout_path(store, thread_id, include_archived, /*require_materialized*/ true)
        .await?
        .map(|resolved| resolved.path)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })
}

fn check_rollout_visibility(
    store: &LocalThreadStore,
    path: &std::path::Path,
    expected: codex_protocol::ThreadId,
    actual: codex_protocol::ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<()> {
    if actual != expected {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!(
                "rollout session metadata id mismatch: expected {expected}, found {actual}",
            ),
        });
    }
    if !include_archived && rollout_path_is_archived(store.config.codex_home.as_path(), path) {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("thread {actual} is archived"),
        });
    }
    Ok(())
}

async fn read_thread_from_resolved_rollout(
    store: &LocalThreadStore,
    params: ReadThreadParams,
    path: std::path::PathBuf,
    payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
    summary_read: RolloutSummaryRead,
) -> ThreadStoreResult<StoredThread> {
    let thread_id = params.thread_id;
    if params.include_history
        && let Ok(header) = read_session_meta_line(&path).await
        && header.meta.id == thread_id
        && header.meta.history_mode == ThreadHistoryMode::Legacy
        && (params.include_archived || !rollout_path_is_archived(&store.config.codex_home, &path))
    {
        let mut thread = read_legacy_rollout_with_history(store, path, header, payload_versions).await?;
        if let Some(metadata) = read_sqlite_metadata(store, thread_id).await? {
            thread.name = sqlite_metadata_name(store, &metadata).await;
        }
        return Ok(thread);
    }
    let mut thread = read_thread_from_rollout_path(store, path.clone(), summary_read, true).await?;
    if let Some(metadata) = read_sqlite_metadata(store, thread_id).await? {
        thread.name = sqlite_metadata_name(store, &metadata).await;
    }
    check_rollout_visibility(store, &path, thread_id, thread.thread_id, params.include_archived)?;
    reject_paginated_history(&thread, params.include_history)?;
    attach_history_if_requested(&mut thread, params.include_history, payload_versions).await?;
    Ok(thread)
}

async fn load_history_items_for_thread_with_versions(
    path: &std::path::Path,
    thread_id: codex_protocol::ThreadId,
    mut payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> std::io::Result<Option<StoredThreadHistory>> {
    if let Some(versions) = payload_versions.as_deref_mut() {
        *versions = None;
    }
    if codex_rollout::try_existing_rollout_path(path).await?.is_none() {
        return Ok(None);
    }
    load_matching_history(path, thread_id, payload_versions).await
}

async fn load_matching_history(
    path: &std::path::Path,
    thread_id: codex_protocol::ThreadId,
    payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> std::io::Result<Option<StoredThreadHistory>> {
    let (items, loaded_thread_id, _, observed, diagnostic_origins) =
        RolloutRecorder::load_rollout_items_with_origins(path, payload_versions.is_some()).await?;
    if loaded_thread_id != Some(thread_id) {
        return Ok(None);
    }
    if let Some(versions) = payload_versions {
        *versions = Some(observed);
    }
    Ok(Some(StoredThreadHistory { thread_id, items, diagnostic_origins }))
}

pub(super) async fn read_thread_by_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
    include_archived: bool,
    include_history: bool,
) -> ThreadStoreResult<StoredThread> {
    read_thread_by_rollout_path_with_payload_versions(
        store,
        rollout_path,
        include_archived,
        include_history,
        None,
    )
    .await
}

pub(super) async fn read_thread_by_rollout_path_with_payload_versions(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
    include_archived: bool,
    include_history: bool,
    payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> ThreadStoreResult<StoredThread> {
    read_thread_at_path(store, rollout_path, include_archived, include_history, payload_versions, true).await
}

pub(super) async fn read_thread_for_search(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
) -> ThreadStoreResult<StoredThread> {
    // Search resolves all names together, including explicit clears, after hydration.
    read_thread_at_path(store, rollout_path, true, false, None, false).await
}

async fn read_thread_at_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
    include_archived: bool,
    include_history: bool,
    payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
    resolve_name: bool,
) -> ThreadStoreResult<StoredThread> {
    let path = resolve_requested_rollout_path(store, rollout_path).await?;
    let archived = rollout_path_is_archived(store.config.codex_home.as_path(), &path);
    // The legacy archive timestamp comes from the rollout summary. Active
    // rows need only the verified physical identity and the SQLite projection.
    let mut checked_missing_sqlite_id = None;
    if !archived && let Ok(header) = read_session_meta_line(&path).await {
        if let Some(mut metadata) = read_sqlite_metadata(store, header.meta.id).await? {
            metadata.rollout_path = path;
            metadata.archived_at = None;
            let name = if resolve_name { sqlite_metadata_name(store, &metadata).await } else { None };
            let mut thread =
                stored_thread_from_resolved_sqlite_metadata(store, metadata, name, Some(header));
            reject_paginated_history(&thread, include_history)?;
            attach_history_if_requested(&mut thread, include_history, payload_versions).await?;
            return Ok(thread);
        }
        if include_history && header.meta.history_mode == ThreadHistoryMode::Legacy {
            return read_legacy_rollout_with_history(store, path, header, payload_versions).await;
        }
        checked_missing_sqlite_id = Some(header.meta.id);
    }
    let mut thread =
        read_thread_from_rollout_path(store, path, RolloutSummaryRead::BestEffort, resolve_name).await?;
    if !include_archived && thread.archived_at.is_some() {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("thread {} is archived", thread.thread_id),
        });
    }
    if checked_missing_sqlite_id != Some(thread.thread_id)
        && let Some(mut metadata) = read_sqlite_metadata(store, thread.thread_id).await?
    {
        // The requested, verified physical location owns archive/path state;
        // the current row owns explicit metadata (including Git null clears).
        metadata.rollout_path = thread.rollout_path.clone().unwrap_or(metadata.rollout_path);
        metadata.archived_at = thread.archived_at;
        let name = if resolve_name { sqlite_metadata_name(store, &metadata).await } else { None };
        thread = stored_thread_from_sqlite_metadata_with_name(store, metadata, name).await?;
    }
    reject_paginated_history(&thread, include_history)?;
    attach_history_if_requested(&mut thread, include_history, payload_versions).await?;
    Ok(thread)
}

pub(super) async fn thread_id_at_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
) -> ThreadStoreResult<codex_protocol::ThreadId> {
    let path = resolve_requested_rollout_path(store, rollout_path).await?;
    match read_session_meta_line(&path).await {
        Ok(line) => Ok(line.meta.id),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Legacy recoverable suffixes may only have the filename identity.
            // Let the existing reader decide whether that history is readable.
            read_thread_from_rollout_path(store, path, RolloutSummaryRead::BestEffort, true)
                .await
                .map(|thread| thread.thread_id)
        }
        Err(error) => Err(ThreadStoreError::Internal {
            message: format!("failed to read session metadata {}: {error}", path.display()),
        }),
    }
}

fn reject_paginated_history(thread: &StoredThread, include_history: bool) -> ThreadStoreResult<()> {
    if include_history {
        reject_paginated_history_mode(thread.history_mode)?;
    }
    Ok(())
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

async fn attach_history_if_requested(
    thread: &mut StoredThread,
    include_history: bool,
    payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> ThreadStoreResult<()> {
    if !include_history {
        return Ok(());
    }
    let thread_id = thread.thread_id;
    let Some(path) = thread.rollout_path.clone() else {
        return Err(ThreadStoreError::Internal {
            message: format!("failed to load thread history for thread {thread_id}"),
        });
    };
    let history = load_history_items_for_thread_with_versions(&path, thread_id, payload_versions)
        .await
        .map_err(|error| history_load_error(&path, thread_id, error))?
        .ok_or_else(|| ThreadStoreError::Internal {
            message: format!(
                "failed to load matching thread history {} for {thread_id}",
                path.display()
            ),
        })?;
    thread.history = Some(history);
    Ok(())
}

async fn read_legacy_rollout_with_history(
    store: &LocalThreadStore,
    path: std::path::PathBuf,
    header: SessionMetaLine,
    mut payload_versions: Option<&mut Option<Vec<codex_rollout::PayloadDependencyVersion>>>,
) -> ThreadStoreResult<StoredThread> {
    if let Some(versions) = payload_versions.as_deref_mut() {
        *versions = None;
    }
    let thread_id = header.meta.id;
    let history = load_rollout_history_with_summary(path.clone(), payload_versions.is_some())
        .await
        .map_err(|error| history_load_error(&path, thread_id, error))?;
    let mut thread =
        project_rollout_summary(store, path.clone(), history.summary, Some(header), true).await?;
    reject_paginated_history(&thread, true)?;
    if history.thread_id != Some(thread_id) || thread.thread_id != thread_id {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "failed to load matching thread history {} for {thread_id}",
                path.display(),
            ),
        });
    }
    if let Some(versions) = payload_versions {
        *versions = Some(history.payload_versions);
    }
    thread.history = Some(StoredThreadHistory {
        thread_id,
        items: history.items,
        diagnostic_origins: history.diagnostic_origins,
    });
    Ok(thread)
}

fn history_load_error(
    path: &std::path::Path,
    thread_id: codex_protocol::ThreadId,
    error: std::io::Error,
) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to load thread history {} for {thread_id}: {error}", path.display()),
    }
}

enum RolloutSummaryRead {
    BestEffort,
    ReportErrors,
}

async fn read_thread_from_rollout_path(
    store: &LocalThreadStore,
    path: std::path::PathBuf,
    summary_read: RolloutSummaryRead,
    resolve_name: bool,
) -> ThreadStoreResult<StoredThread> {
    let item = match summary_read {
        RolloutSummaryRead::BestEffort => {
            read_thread_item_from_rollout_including_empty_preview(path.clone()).await
        }
        RolloutSummaryRead::ReportErrors => {
            try_read_thread_item_from_rollout_including_empty_preview(path.clone())
                .await
                .map_err(|error| ThreadStoreError::Internal {
                    message: format!("failed to read rollout summary {}: {error}", path.display()),
                })?
        }
    };
    project_rollout_summary(store, path, item, None, resolve_name).await
}

async fn project_rollout_summary(
    store: &LocalThreadStore,
    path: std::path::PathBuf,
    item: Option<codex_rollout::ThreadItem>,
    header: Option<SessionMetaLine>,
    resolve_name: bool,
) -> ThreadStoreResult<StoredThread> {
    let archived = rollout_path_is_archived(store.config.codex_home.as_path(), path.as_path());
    let Some(item) = item else {
        let mut thread = stored_thread_from_session_meta(store, path, archived, header).await?;
        hydrate_legacy_name(store, &mut thread, resolve_name).await;
        return Ok(thread);
    };
    if item.preview.is_none() && item.source.is_some() {
        // Keep the legacy head-based fallback for creation facts before
        // the first preview; only its Git projection comes from the full scan.
        let mut thread = stored_thread_from_session_meta(store, path, archived, header).await?;
        if item.thread_id == Some(thread.thread_id) {
            let git_info = git_info_from_parts(item.git_sha, item.git_branch, item.git_origin_url);
            if git_info.is_some() || thread.git_info.as_ref().is_some_and(|git| {
                git.commit_hash.is_some() || git.branch.is_some() || git.repository_url.is_some()
            }) {
                thread.git_info = git_info;
            }
        }
        hydrate_legacy_name(store, &mut thread, resolve_name).await;
        return Ok(thread);
    }
    let mut thread = stored_thread_from_rollout_item(
        item,
        archived,
        store.config.default_model_provider_id.as_str(),
    )
    .ok_or_else(|| ThreadStoreError::Internal {
        message: format!("failed to read thread id from {}", path.display()),
    })?;
    thread.rollout_path = Some(codex_rollout::plain_rollout_path(path.as_path()));
    let header = match header {
        Some(header) => Ok(header),
        None => read_session_meta_line(path.as_path()).await,
    };
    match header {
        Ok(meta_line) => {
            if meta_line.meta.id != thread.thread_id {
                return Err(ThreadStoreError::InvalidRequest {
                    message: format!("rollout session metadata id mismatch in {}", path.display()),
                });
            }
            thread.forked_from_id = meta_line.meta.forked_from_id;
            thread.session_id = Some(meta_line.meta.session_id);
            thread.parent_thread_id = meta_line.meta.parent_thread_id;
            thread.history_mode = meta_line.meta.history_mode;
            thread.thread_source = meta_line.meta.thread_source;
        }
        // The rollout summary recovered the filename identity. Preserve the
        // readable suffix without inventing missing creation-only fields.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "failed to read session metadata {}: {error}",
                    path.display()
                ),
            });
        }
    }
    // The rollout summary already applies later persisted settings to the provider.
    // SessionMeta supplies creation-only fields, not the current provider.
    hydrate_legacy_name(store, &mut thread, resolve_name).await;
    Ok(thread)
}

async fn hydrate_legacy_name(store: &LocalThreadStore, thread: &mut StoredThread, resolve_name: bool) {
    if resolve_name
        && let Ok(Some(title)) =
            find_thread_name_by_id(store.config.codex_home.as_path(), &thread.thread_id).await
    {
        set_thread_name_from_title(thread, title);
    }
}

// Resolve only missing indexed paths. Lazily materialized rows remain readable when no
// rollout exists, while completed archive moves take effect even if index maintenance failed.
pub(super) async fn resolve_sqlite_rollout_location(
    store: &LocalThreadStore,
    metadata: &mut ThreadMetadata,
) -> ThreadStoreResult<Option<SessionMetaLine>> {
    let mut header = read_session_meta_line(&metadata.rollout_path).await.ok();
    let foreign = header.as_ref().is_some_and(|line| line.meta.id != metadata.id);
    if (foreign
        || codex_rollout::existing_rollout_path(&metadata.rollout_path)
            .await
            .is_none())
        && let Some(resolved) = resolve_rollout_path(store, metadata.id, true, true).await?
    {
        metadata.rollout_path = resolved.path;
        header = read_session_meta_line(&metadata.rollout_path).await.ok();
        metadata.archived_at = if resolved.archived {
            Some(metadata.archived_at.unwrap_or(metadata.updated_at))
        } else {
            None
        };
    }
    Ok(header)
}

async fn read_sqlite_metadata(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<Option<ThreadMetadata>> {
    let Some(runtime) = store.state_db().await else {
        return Ok(None);
    };
    // Missing SQLite is a supported legacy mode. A failed canonical read is not
    // absence: falling back in that case could resurrect a revoked index name.
    runtime.get_thread(thread_id).await.map_err(|error| ThreadStoreError::Internal {
        message: format!("failed to read thread metadata for {thread_id}: {error}"),
    })
}

pub(super) async fn stored_thread_from_sqlite_metadata(
    store: &LocalThreadStore,
    metadata: ThreadMetadata,
) -> ThreadStoreResult<StoredThread> {
    let name = sqlite_metadata_name(store, &metadata).await;
    stored_thread_from_sqlite_metadata_with_name(store, metadata, name).await
}

async fn sqlite_metadata_name(store: &LocalThreadStore, metadata: &ThreadMetadata) -> Option<String> {
    if metadata.title_is_explicit {
        return distinct_thread_metadata_title(metadata);
    }
    match distinct_thread_metadata_title(metadata) {
        Some(title) => Some(title),
        None => find_thread_name_by_id(store.config.codex_home.as_path(), &metadata.id)
            .await
            .ok()
            .flatten()
            .filter(|title| !title.trim().is_empty()),
    }
}

pub(super) async fn stored_thread_from_sqlite_metadata_with_name(
    store: &LocalThreadStore,
    mut metadata: ThreadMetadata,
    name: Option<String>,
) -> ThreadStoreResult<StoredThread> {
    let header = resolve_sqlite_rollout_location(store, &mut metadata).await?;
    Ok(stored_thread_from_resolved_sqlite_metadata(store, metadata, name, header))
}

fn stored_thread_from_resolved_sqlite_metadata(
    store: &LocalThreadStore,
    metadata: ThreadMetadata,
    name: Option<String>,
    header: Option<SessionMetaLine>,
) -> StoredThread {
    let name = if metadata.title_is_explicit {
        distinct_thread_metadata_title(&metadata)
    } else {
        name
    };
    // SQLite owns the persisted projection. Session metadata only supplements fields that are
    // not stored in the row, so an unavailable or malformed rollout must not discard the row.
    let header = header.map(|meta_line| meta_line.meta);
    let foreign = header.as_ref().is_some_and(|meta| meta.id != metadata.id);
    let session_meta = header.filter(|meta| meta.id == metadata.id);
    let rollout_path = codex_rollout::plain_rollout_path(metadata.rollout_path.as_path());
    let forked_from_id = session_meta.as_ref().and_then(|meta| meta.forked_from_id);
    let parent_thread_id = metadata
        .current_parent_thread_id
        .or_else(|| session_meta.as_ref().and_then(|meta| meta.parent_thread_id));
    let mut source = parse_session_source(&metadata.source);
    if let Some(current_parent) = metadata.current_parent_thread_id
        && let SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            parent_thread_id,
            ..
        }) = &mut source
    {
        *parent_thread_id = current_parent;
    }
    let history_mode = session_meta
        .as_ref()
        .map(|meta| meta.history_mode)
        .unwrap_or(metadata.history_mode);
    let preview = metadata
        .preview
        .clone()
        .or_else(|| metadata.first_user_message.clone())
        .unwrap_or_default();
    let permission_profile =
        permission_profile_from_metadata_value(&metadata.sandbox_policy, metadata.cwd.as_path());
    StoredThread {
        project_id: metadata.project_id,
        thread_id: metadata.id,
        session_id: metadata
            .session_id
            .or_else(|| session_meta.as_ref().map(|meta| meta.session_id)),
        extra_config: None,
        rollout_path: (!foreign).then_some(rollout_path),
        forked_from_id,
        parent_thread_id,
        preview,
        name,
        model_provider: if metadata.model_provider.is_empty() {
            store.config.default_model_provider_id.clone()
        } else {
            metadata.model_provider
        },
        model: metadata.model,
        reasoning_effort: metadata.reasoning_effort,
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
        recency_at: metadata.recency_at,
        archived_at: metadata.archived_at,
        cwd: metadata.cwd,
        cli_version: metadata.cli_version,
        source,
        history_mode,
        thread_source: metadata.thread_source,
        agent_nickname: metadata.agent_nickname,
        agent_role: metadata.agent_role,
        agent_path: metadata.agent_path,
        git_info: git_info_from_parts(
            metadata.git_sha,
            metadata.git_branch,
            metadata.git_origin_url,
        ),
        approval_mode: parse_or_default(&metadata.approval_mode, AskForApproval::OnRequest),
        permission_profile,
        token_usage: None,
        first_user_message: metadata.first_user_message,
        history: None,
    }
}

async fn stored_thread_from_session_meta(
    store: &LocalThreadStore,
    path: std::path::PathBuf,
    archived: bool,
    header: Option<SessionMetaLine>,
) -> ThreadStoreResult<StoredThread> {
    let meta_line = match header {
        Some(header) => header,
        None => read_required_session_meta_line(path.as_path()).await?,
    };
    Ok(stored_thread_from_meta_line(store, meta_line, path, archived).await)
}

async fn read_required_session_meta_line(
    path: &std::path::Path,
) -> ThreadStoreResult<SessionMetaLine> {
    read_session_meta_line(path)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to read session metadata {}: {err}", path.display()),
        })
}

async fn stored_thread_from_meta_line(
    store: &LocalThreadStore,
    meta_line: SessionMetaLine,
    path: std::path::PathBuf,
    archived: bool,
) -> StoredThread {
    let created_at = parse_rfc3339_non_optional(&meta_line.meta.timestamp).unwrap_or_else(Utc::now);
    let updated_at = tokio::fs::metadata(path.as_path())
        .await
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(DateTime::<Utc>::from)
        .unwrap_or(created_at);
    let rollout_path = codex_rollout::plain_rollout_path(path.as_path());
    StoredThread {
        project_id: None,
        thread_id: meta_line.meta.id,
        session_id: Some(meta_line.meta.session_id),
        extra_config: None,
        rollout_path: Some(rollout_path),
        forked_from_id: meta_line.meta.forked_from_id,
        parent_thread_id: meta_line.meta.parent_thread_id,
        preview: String::new(),
        name: None,
        model_provider: meta_line
            .meta
            .model_provider
            .filter(|provider| !provider.is_empty())
            .unwrap_or_else(|| store.config.default_model_provider_id.clone()),
        model: None,
        reasoning_effort: None,
        created_at,
        updated_at,
        recency_at: updated_at,
        archived_at: archived.then_some(updated_at),
        cwd: meta_line.meta.cwd,
        cli_version: meta_line.meta.cli_version,
        source: meta_line.meta.source,
        history_mode: meta_line.meta.history_mode,
        thread_source: meta_line.meta.thread_source,
        agent_nickname: meta_line.meta.agent_nickname,
        agent_role: meta_line.meta.agent_role,
        agent_path: meta_line.meta.agent_path,
        git_info: meta_line.git,
        approval_mode: AskForApproval::OnRequest,
        permission_profile: PermissionProfile::read_only(),
        token_usage: None,
        first_user_message: None,
        history: None,
    }
}

fn parse_session_source(source: &str) -> SessionSource {
    serde_json::from_str(source)
        .or_else(|_| serde_json::from_value(serde_json::Value::String(source.to_string())))
        .unwrap_or(SessionSource::Unknown)
}

fn parse_or_default<T>(value: &str, default: T) -> T
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(value)
        .or_else(|_| serde_json::from_value(serde_json::Value::String(value.to_string())))
        .unwrap_or(default)
}

fn parse_rfc3339_non_optional(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

