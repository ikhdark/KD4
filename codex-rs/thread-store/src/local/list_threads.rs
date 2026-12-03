use std::collections::HashMap;
use std::collections::HashSet;

use chrono::Duration as ChronoDuration;
use chrono::SecondsFormat;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutRecorder;
use codex_rollout::find_thread_names_by_ids;
use codex_rollout::parse_cursor;
use tokio::task::JoinSet;

use super::LocalThreadStore;
use super::helpers::distinct_thread_metadata_title;
use super::helpers::set_thread_name_from_title;
use super::helpers::stored_thread_from_rollout_item;
use super::helpers::thread_item_titles;
use super::read_thread::stored_thread_from_sqlite_metadata_with_name;
use crate::ListThreadsParams;
use crate::SortDirection;
use crate::ThreadListStorageMode;
use crate::ThreadPage;
use crate::ThreadSortKey;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::types::ThreadListStoragePath;

const THREAD_LIST_CURSOR_PREFIX: &str = "thread-list-v1:";
const STATE_DB_CURSOR_PREFIX: &str = "state-db:";
const SCAN_AND_REPAIR_CURSOR_PREFIX: &str = "scan-and-repair:";
const LIST_SESSION_HEADER_CONCURRENCY: usize = 8;

pub(super) struct BoundThreadListCursor {
    pub(super) storage_path: ThreadListStoragePath,
    pub(super) position: codex_rollout::Cursor,
}

pub(super) struct SelectedRolloutThreads {
    pub(super) page: codex_rollout::ThreadsPage,
    storage_path: ThreadListStoragePath,
    pub(super) state_metadata: HashMap<codex_protocol::ThreadId, codex_state::ThreadMetadata>,
}

pub(super) async fn list_threads(
    store: &LocalThreadStore,
    params: ListThreadsParams,
) -> ThreadStoreResult<ThreadPage> {
    let cursor = params
        .cursor
        .as_deref()
        .map(parse_bound_cursor)
        .transpose()?;
    let state_db = store.state_db().await;
    let hydration_db = state_db.clone();
    let rollout_config = RolloutConfig {
        codex_home: store.config.codex_home.clone(),
        sqlite_home: store.config.sqlite_home.clone(),
        cwd: store.config.codex_home.clone(),
        model_provider_id: store.config.default_model_provider_id.clone(),
    };
    let SelectedRolloutThreads {
        page,
        storage_path,
        mut state_metadata,
    } = select_rollout_threads(
        state_db.clone(),
        &rollout_config,
        store.config.default_model_provider_id.as_str(),
        &params,
        cursor.as_ref(),
    )
    .await?;

    let next_cursor = page
        .next_cursor
        .as_ref()
        .map(|cursor| encode_rollout_cursor(storage_path, cursor))
        .transpose()?;
    let (mut names, mut resolved_title_ids) = thread_item_titles(&page.items);
    // Capture ordering anchors before hydration changes the displayed metadata.
    let canonical_created_at = params.sort_key == ThreadSortKey::CreatedAt
        && storage_path == ThreadListStoragePath::ScanAndRepair
        && cursor.as_ref().is_none_or(|cursor| cursor.position.uses_canonical_created_at());
    let item_backwards_cursors = page
        .items
        .iter()
        .filter_map(|item| {
            let thread_id = item.thread_id.or_else(|| {
                super::helpers::thread_id_from_rollout_path(&item.path)
            })?;
            let timestamp = match params.sort_key {
                ThreadSortKey::CreatedAt
                    if storage_path == ThreadListStoragePath::ScanAndRepair =>
                {
                    item.created_at_scan_key(canonical_created_at)
                }
                ThreadSortKey::CreatedAt => item.created_at.clone(),
                ThreadSortKey::UpdatedAt => item.updated_at.clone(),
                ThreadSortKey::RecencyAt => {
                    item.recency_at.clone().or_else(|| item.updated_at.clone())
                }
            }?;
            let timestamp = chrono::DateTime::parse_from_rfc3339(&timestamp)
                .ok()?
                .with_timezone(&chrono::Utc);
            let position = backwards_cursor_position(timestamp, params.sort_direction)?;
            let position = if canonical_created_at {
                format!("{}{position}", codex_rollout::Cursor::CANONICAL_CREATED_AT_PREFIX)
            } else {
                position
            };
            Some((thread_id, bind_cursor(storage_path, &position)))
        })
        .collect::<HashMap<_, _>>();
    if storage_path != ThreadListStoragePath::StateDb
        && let Some(state_db_ctx) = hydration_db.as_deref()
    {
        let ids = page.items.iter().filter_map(|item| {
            item.thread_id.or_else(|| super::helpers::thread_id_from_rollout_path(&item.path))
        }).collect::<Vec<_>>();
        if !ids.is_empty() {
            let metadata = state_db_ctx.get_threads_for_listing(&ids).await.map_err(|error| {
                ThreadStoreError::Internal {
                    message: format!("failed to read canonical listing metadata: {error}"),
                }
            })?;
            state_metadata = metadata.into_iter().map(|metadata| (metadata.id, metadata)).collect();
        }
    }
    let mut items = Vec::with_capacity(page.items.len());
    let mut hydration = Vec::with_capacity(page.items.len());
    for item in page.items {
        let Some(mut thread) = stored_thread_from_rollout_item(
            item,
            params.archived,
            store.config.default_model_provider_id.as_str(),
        ) else {
            continue;
        };
        let relation_parent_thread_id = thread.parent_thread_id;
        let metadata = state_metadata.remove(&thread.thread_id);
        if let Some(metadata) = metadata {
            let name = distinct_thread_metadata_title(&metadata);
            if metadata.title_is_explicit {
                resolved_title_ids.insert(thread.thread_id);
                names.remove(&thread.thread_id);
                if let Some(title) = name.as_ref() {
                    names.insert(thread.thread_id, title.clone());
                }
                thread.name = name.clone();
            }
            if let Some(title) = name.as_ref() {
                resolved_title_ids.insert(thread.thread_id);
                names
                    .entry(thread.thread_id)
                    .or_insert_with(|| title.clone());
            }
            hydration.push((items.len(), metadata, name, relation_parent_thread_id));
        }
        items.push(thread);
    }
    let mut attempted_headers = HashSet::new();
    let mut next = hydration.into_iter();
    let mut pending = JoinSet::new();
    loop {
        while pending.len() < LIST_SESSION_HEADER_CONCURRENCY {
            let Some((index, metadata, name, relation_parent_thread_id)) = next.next() else { break };
            let store = store.clone();
            pending.spawn(async move {
                let authoritative =
                    stored_thread_from_sqlite_metadata_with_name(&store, metadata, name).await;
                (index, relation_parent_thread_id, authoritative)
            });
        }
        let Some(result) = pending.join_next().await else { break };
        let (index, relation_parent_thread_id, authoritative_thread) = result.map_err(|error|
            ThreadStoreError::Internal {
                message: format!("thread-list metadata hydration worker failed: {error}"),
            }
        )?;
        let authoritative_thread = authoritative_thread?;
        attempted_headers.insert(index);
        let thread = &mut items[index];
        if storage_path == ThreadListStoragePath::StateDb {
            *thread = authoritative_thread;
        } else {
            // The recorder has already reconciled the scan and only overlaid
            // SQLite fields when repair succeeded. Do not replace its filesystem
            // evidence with a readable but stale row after a failed repair.
            thread.project_id = authoritative_thread.project_id;
            thread.parent_thread_id = authoritative_thread.parent_thread_id;
            thread.session_id = authoritative_thread.session_id;
            thread.extra_config = authoritative_thread.extra_config;
            thread.forked_from_id = authoritative_thread.forked_from_id;
            thread.model = authoritative_thread.model;
            thread.reasoning_effort = authoritative_thread.reasoning_effort;
            thread.thread_source = authoritative_thread.thread_source;
            thread.agent_path = authoritative_thread.agent_path;
            thread.approval_mode = authoritative_thread.approval_mode;
            thread.permission_profile = authoritative_thread.permission_profile;
            thread.token_usage = authoritative_thread.token_usage;
        }
        if params.relation_filter.is_some() {
            thread.parent_thread_id = relation_parent_thread_id;
        }
    }
    hydrate_missing_session_headers(&mut items, &attempted_headers).await?;

    let thread_ids = items
        .iter()
        .map(|thread| thread.thread_id)
        .collect::<HashSet<_>>();
    let unresolved_thread_ids = thread_ids
        .difference(&resolved_title_ids)
        .copied()
        .collect::<HashSet<_>>();
    if !unresolved_thread_ids.is_empty()
        && let Ok(legacy_names) =
            find_thread_names_by_ids(store.config.codex_home.as_path(), &unresolved_thread_ids)
                .await
    {
        for (thread_id, title) in legacy_names {
            names.entry(thread_id).or_insert(title);
        }
    }
    for thread in &mut items {
        if let Some(title) = names.get(&thread.thread_id).cloned() {
            set_thread_name_from_title(thread, title);
        }
    }

    let backwards_cursor = items
        .first()
        .and_then(|thread| item_backwards_cursors.get(&thread.thread_id).cloned());

    Ok(ThreadPage {
        items,
        next_cursor,
        backwards_cursor,
        item_backwards_cursors,
    })
}

async fn hydrate_missing_session_headers(
    items: &mut [crate::StoredThread],
    attempted_headers: &HashSet<usize>,
) -> ThreadStoreResult<()> {
    let mut next = 0..items.len();
    let mut pending = JoinSet::new();
    loop {
        while pending.len() < LIST_SESSION_HEADER_CONCURRENCY {
            let Some(index) = next.next() else {
                break;
            };
            let thread = &items[index];
            if !attempted_headers.contains(&index)
                && thread.session_id.is_none()
                && let Some(path) = thread.rollout_path.clone()
            {
                pending.spawn(async move {
                    (index, codex_rollout::read_session_meta_line(&path).await)
                });
            }
        }
        let Some(result) = pending.join_next().await else {
            return Ok(());
        };
        let (index, header) = result.map_err(|error| ThreadStoreError::Internal {
            message: format!("thread-list session header worker failed: {error}"),
        })?;
        let thread = &mut items[index];
        if let Ok(header) = header
            && header.meta.id == thread.thread_id
        {
            // Completion order is unrelated to page or cursor order.
            thread.session_id = Some(header.meta.session_id);
            thread.forked_from_id = header.meta.forked_from_id;
            thread.thread_source = header.meta.thread_source;
        }
    }
}

pub(super) async fn select_rollout_threads(
    state_db: Option<codex_rollout::StateDbHandle>,
    config: &RolloutConfig,
    default_model_provider_id: &str,
    params: &ListThreadsParams,
    cursor: Option<&BoundThreadListCursor>,
) -> ThreadStoreResult<SelectedRolloutThreads> {
    // Only an unbound default request can change path, so nothing else reads
    // the certification row. An ascending listing starts at the oldest rows,
    // where rows of removed rollouts concentrate and an index page can come
    // back empty where the scan returns threads, so it keeps the scan.
    let index_fresh = match state_db.as_deref() {
        Some(state_db)
            if cursor.is_none()
                && params.storage_mode == ThreadListStorageMode::PreferStateDb
                && params.project_id.is_none()
                && params.relation_filter.is_none()
                && params.sort_direction == SortDirection::Desc =>
        {
            thread_index_recently_certified(state_db).await
        }
        _ => false,
    };
    match storage_path_for_request(params, cursor, index_fresh)? {
        ThreadListStoragePath::StateDb => {
            // Serve the current catalog without waiting for backfill certification.
            // Desktop's sidebar and sub-agent listings use this path, and historical
            // payload gaps can keep certification withdrawn indefinitely.
            list_state_threads_for_storage(
                state_db,
                config,
                params,
                cursor.map(|cursor| &cursor.position),
            )
            .await
        }
        ThreadListStoragePath::ScanAndRepair => {
            let page = list_rollout_threads_for_storage(
                state_db,
                config,
                default_model_provider_id,
                params,
                cursor.map(|cursor| &cursor.position),
            )
            .await?;
            Ok(SelectedRolloutThreads {
                page,
                storage_path: ThreadListStoragePath::ScanAndRepair,
                state_metadata: HashMap::new(),
            })
        }
    }
}

async fn list_state_threads_for_storage(
    state_db: Option<codex_rollout::StateDbHandle>,
    config: &RolloutConfig,
    params: &ListThreadsParams,
    cursor: Option<&codex_rollout::Cursor>,
) -> ThreadStoreResult<SelectedRolloutThreads> {
    // An empty cwd filter still queries the required state DB (codex-state
    // matches no rows for it), so an unavailable DB is reported as an error
    // rather than as an apparently exhausted listing.
    let state_page = codex_rollout::state_integration::list_threads_db(
        state_db.as_deref(),
        config.codex_home.as_path(),
        params.page_size,
        cursor,
        params.sort_key,
        params.sort_direction,
        params.allowed_sources.as_slice(),
        params.model_providers.as_deref(),
        params.cwd_filters.as_deref(),
        params.relation_filter,
        params.archived,
        params.project_id.as_ref().map(Option::as_deref),
        params.search_term.as_deref(),
    )
    .await
    .ok_or_else(|| ThreadStoreError::Internal {
        message: "state DB unavailable for thread listing".to_string(),
    })?;
    let state_metadata = state_page
        .items
        .iter()
        .map(|metadata| (metadata.id, metadata.clone()))
        .collect();

    Ok(SelectedRolloutThreads {
        page: state_page.try_into().map_err(|error| ThreadStoreError::Internal {
            message: format!("failed to build state DB thread-list page: {error}"),
        })?,
        storage_path: ThreadListStoragePath::StateDb,
        state_metadata,
    })
}

pub(super) async fn list_rollout_threads_for_storage(
    state_db: Option<codex_rollout::StateDbHandle>,
    config: &RolloutConfig,
    default_model_provider_id: &str,
    params: &ListThreadsParams,
    cursor: Option<&codex_rollout::Cursor>,
) -> ThreadStoreResult<codex_rollout::ThreadsPage> {
    let sort_key = params.sort_key;
    let sort_direction = params.sort_direction;
    if params.relation_filter.is_some() {
        return Err(ThreadStoreError::InvalidRequest {
            message: "relationship-filtered thread listing requires state DB storage"
                .to_string(),
        });
    }

    let page = if params.archived {
        RolloutRecorder::list_archived_threads(
            state_db,
            config,
            params.page_size,
            cursor,
            sort_key,
            sort_direction,
            params.allowed_sources.as_slice(),
            params.model_providers.as_deref(),
            params.cwd_filters.as_deref(),
            default_model_provider_id,
            params.search_term.as_deref(),
        )
        .await
    } else {
        RolloutRecorder::list_threads(
            state_db,
            config,
            params.page_size,
            cursor,
            sort_key,
            sort_direction,
            params.allowed_sources.as_slice(),
            params.model_providers.as_deref(),
            params.cwd_filters.as_deref(),
            default_model_provider_id,
            params.search_term.as_deref(),
        )
        .await
    };
    page.map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to list threads: {err}"),
    })
}

/// Longest age of the last completed rollout reconciliation for which the index
/// still stands in for a scan: three of its one-minute refresh intervals, so one
/// bounded pass that had to resume does not send a listing back to the scan.
const MAX_CERTIFIED_INDEX_AGE_SECONDS: i64 = 180;

/// Whether the periodic rollout reconciliation certified the index against the
/// rollout roots recently enough to serve a default listing from it. A withdrawn
/// certification, an unreadable row, a completion older than the bound or a
/// timestamp ahead of this clock all mean no.
async fn thread_index_recently_certified(state_db: &codex_state::StateRuntime) -> bool {
    let Ok(state) = state_db.get_backfill_state().await else {
        return false;
    };
    state.coverage_certified()
        && state.last_success_at.is_some_and(|certified_at| {
            let age = chrono::Utc::now().signed_duration_since(certified_at);
            age >= ChronoDuration::zero()
                && age <= ChronoDuration::seconds(MAX_CERTIFIED_INDEX_AGE_SECONDS)
        })
}

fn storage_path_for_request(
    params: &ListThreadsParams,
    cursor: Option<&BoundThreadListCursor>,
    index_fresh: bool,
) -> ThreadStoreResult<ThreadListStoragePath> {
    if params.project_id.is_some() {
        if params.storage_mode == ThreadListStorageMode::ScanAndRepair {
            return Err(ThreadStoreError::InvalidRequest {
                message: "project-filtered thread listing requires state DB storage".to_string(),
            });
        }
        if cursor.is_some_and(|cursor| cursor.storage_path != ThreadListStoragePath::StateDb) {
            return Err(ThreadStoreError::InvalidRequest {
                message: "project-filtered thread listing requires a state DB cursor".to_string(),
            });
        }
    }

    if params.relation_filter.is_some()
        && params.storage_mode == ThreadListStorageMode::ScanAndRepair
    {
        return Err(ThreadStoreError::InvalidRequest {
            message:
                "relationship-filtered thread listing does not support scan-and-repair storage"
                    .to_string(),
        });
    }

    if let Some(cursor) = cursor {
        if params.relation_filter.is_some() && cursor.storage_path != ThreadListStoragePath::StateDb
        {
            return Err(ThreadStoreError::InvalidRequest {
                message: "relationship-filtered thread listing requires a state DB cursor"
                    .to_string(),
            });
        }
        let explicitly_requested_path = match params.storage_mode {
            ThreadListStorageMode::PreferStateDb => None,
            ThreadListStorageMode::StateDbOnly => Some(ThreadListStoragePath::StateDb),
            ThreadListStorageMode::ScanAndRepair => Some(ThreadListStoragePath::ScanAndRepair),
        };
        if explicitly_requested_path.is_some_and(|path| path != cursor.storage_path) {
            return Err(ThreadStoreError::InvalidRequest {
                message: "thread-list cursor storage does not match the requested storage mode"
                    .to_string(),
            });
        }
        return Ok(cursor.storage_path);
    }

    if params.relation_filter.is_some() || params.project_id.is_some() {
        return Ok(ThreadListStoragePath::StateDb);
    }
    Ok(match params.storage_mode {
        // The periodic reconciliation is the index's freshness contract: while
        // its last completed pass is recent, the index is the catalog a scan
        // would rebuild, without re-reading every rollout on the page.
        ThreadListStorageMode::PreferStateDb if index_fresh => ThreadListStoragePath::StateDb,
        // A completed one-time backfill is not a current root-coverage proof:
        // another writer can publish or move a rollout without updating SQL.
        // Reuse canonical scan/repair until the index has a durable freshness
        // contract. Explicit DB views and already-bound cursors stay DB-only.
        ThreadListStorageMode::PreferStateDb => ThreadListStoragePath::ScanAndRepair,
        ThreadListStorageMode::StateDbOnly => ThreadListStoragePath::StateDb,
        ThreadListStorageMode::ScanAndRepair => ThreadListStoragePath::ScanAndRepair,
    })
}

pub(super) fn parse_bound_cursor(token: &str) -> ThreadStoreResult<BoundThreadListCursor> {
    let payload = token
        .strip_prefix(THREAD_LIST_CURSOR_PREFIX)
        .ok_or_else(|| ThreadStoreError::InvalidRequest {
            message: format!("invalid cursor: {token}"),
        })?;
    let (storage_path, position) =
        if let Some(position) = payload.strip_prefix(STATE_DB_CURSOR_PREFIX) {
            (ThreadListStoragePath::StateDb, position)
        } else if let Some(position) = payload.strip_prefix(SCAN_AND_REPAIR_CURSOR_PREFIX) {
            (ThreadListStoragePath::ScanAndRepair, position)
        } else {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!("invalid cursor: {token}"),
            });
        };
    let position = parse_cursor(position).ok_or_else(|| ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {token}"),
    })?;
    Ok(BoundThreadListCursor {
        storage_path,
        position,
    })
}

pub(super) fn encode_rollout_cursor(
    storage_path: ThreadListStoragePath,
    cursor: &codex_rollout::Cursor,
) -> ThreadStoreResult<String> {
    let position = serde_json::to_value(cursor)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "failed to serialize thread-list cursor".to_string(),
        })?;
    Ok(bind_cursor(storage_path, &position))
}

pub(super) fn bind_cursor(storage_path: ThreadListStoragePath, position: &str) -> String {
    let storage_prefix = match storage_path {
        ThreadListStoragePath::StateDb => STATE_DB_CURSOR_PREFIX,
        ThreadListStoragePath::ScanAndRepair => SCAN_AND_REPAIR_CURSOR_PREFIX,
    };
    format!("{THREAD_LIST_CURSOR_PREFIX}{storage_prefix}{position}")
}

pub(super) fn backwards_cursor_position(
    timestamp: chrono::DateTime<chrono::Utc>,
    sort_direction: SortDirection,
) -> Option<String> {
    let timestamp = match sort_direction {
        SortDirection::Asc => timestamp.checked_add_signed(ChronoDuration::milliseconds(1))?,
        SortDirection::Desc => timestamp.checked_sub_signed(ChronoDuration::milliseconds(1))?,
    };
    Some(timestamp.to_rfc3339_opts(SecondsFormat::Millis, true))
}

