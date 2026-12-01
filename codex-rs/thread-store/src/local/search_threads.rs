use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::hash::Hasher;
use std::time::Instant;

use codex_install_context::InstallContext;
use codex_protocol::ThreadId;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutRecorder;
use codex_rollout::RolloutSearchQuery;
use codex_rollout::find_thread_names_by_ids;
use codex_rollout::parse_cursor;
use tokio::task::JoinSet;

use super::LocalThreadStore;
use super::helpers::distinct_thread_title;
use super::helpers::set_thread_name_from_title;
use super::helpers::thread_item_titles;
use super::list_threads::BoundThreadListCursor;
use super::list_threads::encode_rollout_cursor;
use super::list_threads::parse_bound_cursor;
use crate::SearchThreadsParams;
use crate::StoredThreadSearchResult;
use crate::ThreadSearchPage;
use crate::ThreadSortKey;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;


const SEARCH_RECONCILIATION_CONCURRENCY: usize = 8;
const SEARCH_HYDRATION_CONCURRENCY: usize = 8;

struct ThreadSearchItem {
    item: codex_rollout::ThreadItem,
    snippet: String,
    metadata: Option<codex_state::ThreadMetadata>,
}

pub(super) async fn search_threads(
    store: &LocalThreadStore,
    params: SearchThreadsParams,
) -> ThreadStoreResult<ThreadSearchPage> {
    let mut observation =
        tracing::enabled!(target: "codex_storage_search_phases", tracing::Level::TRACE)
            .then(SearchObservation::new);
    let result = search_threads_inner(store, params, &mut observation).await;
    if let Some(observation) = observation {
        observation.emit(&result);
    }
    result
}

struct SearchObservation {
    started: Instant,
    phase_started: Option<Instant>,
    phases_us: [u64; 4],
    matched_rollouts: u64,
    reconciled_rollouts: u64,
}

impl SearchObservation {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            phase_started: None,
            phases_us: [0; 4],
            matched_rollouts: 0,
            reconciled_rollouts: 0,
        }
    }

    fn advance(observation: &mut Option<Self>, completed_phase: Option<usize>) {
        if let Some(observation) = observation {
            let now = Instant::now();
            if let Some(index) = completed_phase
                && let Some(started) = observation.phase_started
            {
                observation.phases_us[index] = now.duration_since(started).as_micros() as u64;
            }
            observation.phase_started = Some(now);
        }
    }

    fn emit(self, result: &ThreadStoreResult<ThreadSearchPage>) {
        let [content_search_us, reconciliation_us, selection_us, hydration_us] = self.phases_us;
        tracing::trace!(target: "codex_storage_search_phases",
            stage = "local_thread_search", success = result.is_ok(),
            elapsed_us = self.started.elapsed().as_micros() as u64,
            content_search_us, reconciliation_us, selection_us, hydration_us,
            matched_rollouts = self.matched_rollouts, reconciled_rollouts = self.reconciled_rollouts,
            selected_rows = result.as_ref().map_or(0, |page| page.items.len()) as u64);
    }
}

async fn search_threads_inner(
    store: &LocalThreadStore,
    params: SearchThreadsParams,
    observation: &mut Option<SearchObservation>,
) -> ThreadStoreResult<ThreadSearchPage> {
    if params.page_size == 0 {
        return Err(ThreadStoreError::InvalidRequest {
            message: "page size must be greater than zero".to_string(),
        });
    }
    let search_term = params.search_term.as_str();
    if search_term.is_empty() {
        return Err(ThreadStoreError::InvalidRequest {
            message: "thread/search requires search_term".to_string(),
        });
    }
    let state_db = store.state_db().await;
    let mut storage_path = if state_db.is_some() {
        crate::types::ThreadListStoragePath::StateDb
    } else {
        crate::types::ThreadListStoragePath::ScanAndRepair
    };
    let cursor = params
        .cursor
        .as_deref()
        .map(|cursor| {
            if cursor.starts_with("thread-list-v1:") {
                let bound = parse_bound_cursor(cursor)?;
                storage_path = bound.storage_path;
                return Ok(bound.position);
            }
            parse_cursor(cursor).ok_or_else(|| ThreadStoreError::InvalidRequest {
                message: format!("invalid cursor: {cursor}"),
            })
        })
        .transpose()?;
    let rollout_config = RolloutConfig {
        codex_home: store.config.codex_home.clone(),
        sqlite_home: store.config.sqlite_home.clone(),
        cwd: store.config.codex_home.clone(),
        model_provider_id: store.config.default_model_provider_id.clone(),
    };
    let rg_command = InstallContext::current().rg_command();
    let query = RolloutSearchQuery::new(search_term).map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to prepare rollout search: {err}"),
    })?;
    SearchObservation::advance(observation, /*completed_phase*/ None);
    let mut matching_rollouts = query
        .search_matches(
            rg_command.as_path(),
            store.config.codex_home.as_path(),
            params.archived,
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to search rollout contents: {err}"),
        })?;
    SearchObservation::advance(observation, Some(0));
    if let Some(observation) = observation.as_mut() {
        observation.matched_rollouts = matching_rollouts.len() as u64;
    }
    // Raw hits can come from metadata, command output, or another record
    // without a returnable conversation excerpt. Do not reconcile them.
    matching_rollouts.retain(|_, snippet| snippet.is_some());
    let mut source_excluded = HashSet::new();
    let mut candidate_ids = HashSet::new();
    if state_db.is_none() {
        for path in matching_rollouts.keys() {
            if let Some(item) = codex_rollout::read_thread_item_from_rollout(path.clone()).await {
                if !params.allowed_sources.is_empty()
                    && item
                        .source
                        .as_ref()
                        .is_none_or(|source| !params.allowed_sources.contains(source))
                {
                    source_excluded.insert(path.clone());
                }
            } else {
                if let Ok(header) = codex_rollout::read_session_meta_line(path).await {
                    if !params.allowed_sources.is_empty()
                        && !params.allowed_sources.contains(&header.meta.source)
                    {
                        source_excluded.insert(path.clone());
                        continue;
                    }
                    // Valid empty-preview archives remain listable.
                    if params.archived {
                        continue;
                    }
                }
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "search catalog cannot represent a confirmed visible match at {}",
                        path.display()
                    ),
                });
            }
        }
    }
    if let Some(runtime) = state_db.as_ref() {
        // These paths were already discovered by content search. Missing or
        // stale index rows must not silently exclude canonical matches.
        let state_sources: HashSet<_> = params
            .allowed_sources
            .iter()
            .map(|source| match serde_json::to_value(source) {
                Ok(serde_json::Value::String(source)) => source,
                Ok(source) => source.to_string(),
                Err(_) => String::new(),
            })
            .collect();
        let candidate_lanes = std::sync::Arc::new(std::array::from_fn::<_, SEARCH_RECONCILIATION_CONCURRENCY, _>(
            |_| tokio::sync::Mutex::new(()),
        ));
        let mut paths = matching_rollouts.keys();
        loop {
            let mut pending = JoinSet::new();
            for (position, path) in paths
                .by_ref()
                .take(SEARCH_RECONCILIATION_CONCURRENCY)
                .enumerate()
            {
                let path = path.clone();
                let runtime = std::sync::Arc::clone(runtime);
                let candidate_lanes = std::sync::Arc::clone(&candidate_lanes);
                let provider = store.config.default_model_provider_id.clone();
                let observe = observation.is_some();
                let archived = params.archived;
                pending.spawn(async move {
                    let result = reconcile_search_candidate(
                        &runtime,
                        &path,
                        &provider,
                        archived,
                        observe,
                        &candidate_lanes,
                    )
                    .await;
                    (position, path, result)
                });
            }
            if pending.is_empty() {
                break;
            }
            if let Some(observation) = observation.as_mut() {
                observation.reconciled_rollouts += pending.len() as u64;
            }
            let mut batch = Vec::with_capacity(pending.len());
            while let Some(result) = pending.join_next().await {
                batch.push(result.map_err(|error| ThreadStoreError::Internal {
                    message: format!("thread search reconciliation task failed: {error}"),
                })?);
            }
            batch.sort_unstable_by_key(|(position, _, _)| *position);
            for (_, path, result) in batch {
                let (id, row) = result?;
                let eligible = row.as_ref().is_none_or(|row| {
                    params.allowed_sources.is_empty()
                        || serde_json::from_str(&row.source)
                            .or_else(|_| {
                                serde_json::from_value(serde_json::Value::String(row.source.clone()))
                            })
                            .is_ok_and(|source| params.allowed_sources.contains(&source))
                });
                if let Some(row) = row.as_ref()
                    && storage_path == crate::types::ThreadListStoragePath::StateDb
                    && !state_sources.is_empty()
                    && !state_sources.contains(&row.source)
                    && codex_rollout::plain_rollout_path(&row.rollout_path) == path
                {
                    source_excluded.insert(path);
                    continue;
                }
                candidate_ids.insert(id);
                // Archived discovery accepts empty previews.
                if eligible
                    && !params.archived
                    && row.as_ref().is_none_or(|row| {
                        row.preview
                            .as_ref()
                            .or(row.first_user_message.as_ref())
                            .is_none_or(std::string::String::is_empty)
                    })
                {
                    return Err(ThreadStoreError::Internal {
                        message: format!(
                            "search index cannot represent a confirmed visible match at {}",
                            path.display()
                        ),
                    });
                }
            }
        }
    }
    matching_rollouts.retain(|path, _| !source_excluded.contains(path));
    SearchObservation::advance(observation, Some(1));
    if matching_rollouts.is_empty() {
        return Ok(ThreadSearchPage {
            items: Vec::new(),
            next_cursor: None,
        });
    }
    let mut matching_items = Vec::new();
    let mut page_cursor = cursor;
    let candidate_ids = candidate_ids.into_iter().collect::<Vec<_>>();
    let scan_page_size = params.page_size.saturating_add(1).min(2048);
    let mut remaining_rollouts = matching_rollouts;

    loop {
        let bound_cursor = page_cursor.map(|position| BoundThreadListCursor {
            storage_path,
            position,
        });
        let (page, mut state_metadata) =
            if storage_path == crate::types::ThreadListStoragePath::ScanAndRepair {
                let matches_path = |path: &std::path::Path| {
                    remaining_rollouts.contains_key(path)
                        || (path.extension().is_some_and(|extension| extension == "zst")
                            && remaining_rollouts
                                .contains_key(&codex_rollout::plain_rollout_path(path)))
                };
                let page = RolloutRecorder::list_matching_rollouts(
                    state_db.clone(),
                    &rollout_config,
                    params.page_size.saturating_add(1),
                    bound_cursor.as_ref().map(|cursor| &cursor.position),
                    params.sort_key,
                    params.sort_direction,
                    &params.allowed_sources,
                    &store.config.default_model_provider_id,
                    params.archived,
                    &matches_path,
                )
                .await
                .map_err(|error| ThreadStoreError::Internal {
                    message: format!("failed to list threads: {error}"),
                })?;
                (page, HashMap::new())
            } else {
                let state_page = codex_rollout::state_integration::list_search_threads_db(
                    state_db.as_deref(),
                    &store.config.codex_home,
                    scan_page_size,
                    bound_cursor.as_ref().map(|cursor| &cursor.position),
                    params.sort_key,
                    params.sort_direction,
                    &params.allowed_sources,
                    params.archived,
                    &candidate_ids,
                )
                .await
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: "state DB unavailable for thread listing".to_string(),
                })?;
                let metadata = state_page.items.iter()
                    .map(|metadata| (metadata.id, metadata.clone()))
                    .collect();
                let page: codex_rollout::ThreadsPage =
                    state_page.try_into().map_err(|error| ThreadStoreError::Internal {
                        message: format!("failed to build state DB thread-list page: {error}"),
                    })?;
                (page, metadata)
            };
        for item in page.items {
            let logical_path = codex_rollout::plain_rollout_path(item.path.as_path());
            // A raw rollout match may be outside user or assistant message text.
            // Search already checked these candidates for a supported snippet.
            let Some(snippet) = remaining_rollouts
                .remove(logical_path.as_path())
                .flatten()
            else {
                continue;
            };
            let metadata = item
                .thread_id
                .and_then(|id| state_metadata.remove(&id));
            matching_items.push(ThreadSearchItem {
                item,
                snippet,
                metadata,
            });
            if matching_items.len() > params.page_size {
                break;
            }
        }
        page_cursor = page.next_cursor;
        if matching_items.len() > params.page_size
            || remaining_rollouts.is_empty()
            || page_cursor.is_none()
        {
            break;
        }
    }

    // Unconsumed candidates are no longer needed while hydrating this page.
    drop(remaining_rollouts);

    let more_matches_available = matching_items.len() > params.page_size;
    matching_items.truncate(params.page_size);
    let next_cursor = if more_matches_available {
        Some(
            matching_items
                .last()
                .and_then(|item| {
                    cursor_from_thread_search_item(item, params.sort_key, storage_path)
                })
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: "failed to construct required thread search cursor".to_string(),
                })?,
        )
    } else {
        None
    }
    .as_ref()
    .map(|cursor| encode_rollout_cursor(storage_path, cursor))
    .transpose()?;
    SearchObservation::advance(observation, Some(2));

    let (names, resolved_title_ids) =
        thread_item_titles(matching_items.iter().map(|item| &item.item));
    let mut items = Vec::with_capacity(matching_items.len());
    let mut pending_items = matching_items.into_iter();
    loop {
        let mut pending = JoinSet::new();
        for (position, item) in pending_items
            .by_ref()
            .take(SEARCH_HYDRATION_CONCURRENCY)
            .enumerate()
        {
            let store = store.clone();
            let sort_key = params.sort_key;
            let sort_direction = params.sort_direction;
            pending.spawn(async move {
                (
                    position,
                    hydrate_search_item(&store, item, sort_key, sort_direction, storage_path).await,
                )
            });
        }
        let batch_size = pending.len();
        if batch_size == 0 {
            break;
        }
        let mut batch = Vec::with_capacity(batch_size);
        while let Some(result) = pending.join_next().await {
            batch.push(result.map_err(|error| ThreadStoreError::Internal {
                message: format!("thread search hydration task failed: {error}"),
            })?);
        }
        batch.sort_unstable_by_key(|(position, _)| *position);
        for (_, result) in batch {
            items.push(result?);
        }
    }
    set_thread_search_result_names(store, &mut items, names, resolved_title_ids).await?;
    SearchObservation::advance(observation, Some(3));

    Ok(ThreadSearchPage { items, next_cursor })
}

async fn reconcile_search_candidate(
    runtime: &codex_state::StateRuntime,
    path: &std::path::Path,
    provider: &str,
    archived: bool,
    observe: bool,
    lanes: &[tokio::sync::Mutex<()>; SEARCH_RECONCILIATION_CONCURRENCY],
) -> ThreadStoreResult<(ThreadId, Option<codex_state::ThreadMetadata>)> {
    let identity_error = |error: std::io::Error| ThreadStoreError::Internal {
        message: error.to_string(),
    };
    let id = codex_rollout::verified_rollout_thread_id(path)
        .await
        .map_err(identity_error)?;
    // Aliases of a thread must not race to rebind its canonical catalog row.
    let mut hash = std::hash::DefaultHasher::new();
    id.hash(&mut hash);
    let lane = hash.finish() as usize % lanes.len();
    let _lane = lanes[lane].lock().await;
    let (reconciled, row_observation) = codex_rollout::state_integration::reconcile_search_rollout_for_id(
        runtime, path, provider, archived, id, observe,
    )
    .await;
    if let Some(row_observation) = row_observation {
        row_observation.emit(reconciled, reconciled.then_some(id));
    }
    if !reconciled {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "search index reconciliation is incomplete for {}; retry after storage recovers",
                path.display()
            ),
        });
    }
    let row = runtime.get_thread(id).await.map_err(|error| ThreadStoreError::Internal {
        message: error.to_string(),
    })?;
    Ok((id, row))
}

async fn hydrate_search_item(
    store: &LocalThreadStore,
    item: ThreadSearchItem,
    sort_key: ThreadSortKey,
    sort_direction: crate::SortDirection,
    storage_path: crate::types::ThreadListStoragePath,
) -> ThreadStoreResult<StoredThreadSearchResult> {
    let backwards_cursor = cursor_from_thread_search_item(&item, sort_key, storage_path)
        .and_then(|cursor| serde_json::to_value(cursor).ok())
        .and_then(|value| value.as_str().map(str::to_owned))
        .and_then(|position| chrono::DateTime::parse_from_rfc3339(position.split('|').next()?).ok())
        .and_then(|timestamp| {
            super::list_threads::backwards_cursor_position(
                timestamp.with_timezone(&chrono::Utc),
                sort_direction,
            )
        })
        .map(|position| super::list_threads::bind_cursor(storage_path, &position));
    let thread = if let Some(metadata) = item.metadata {
        super::read_thread::stored_thread_from_sqlite_metadata_with_name(store, metadata, None)
            .await?
    } else {
        super::read_thread::read_thread_by_rollout_path(store, item.item.path, true, false).await?
    };
    Ok(StoredThreadSearchResult {
        thread,
        snippet: item.snippet,
        backwards_cursor,
    })
}

fn cursor_from_thread_search_item(
    item: &ThreadSearchItem,
    sort_key: ThreadSortKey,
    storage_path: crate::types::ThreadListStoragePath,
) -> Option<codex_rollout::Cursor> {
    if storage_path == crate::types::ThreadListStoragePath::StateDb
        && let Some(metadata) = &item.metadata
    {
        let timestamp = match sort_key {
            ThreadSortKey::CreatedAt => metadata.created_at,
            ThreadSortKey::UpdatedAt => metadata.updated_at,
            ThreadSortKey::RecencyAt => metadata.recency_at,
        };
        return parse_cursor(&format!("{}|{}", timestamp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true), metadata.id));
    }
    let physical_created_at = (storage_path == crate::types::ThreadListStoragePath::ScanAndRepair)
        .then(|| codex_rollout::rollout_created_at_key(&item.item.path))
        .flatten();
    let timestamp = match sort_key {
        ThreadSortKey::CreatedAt => physical_created_at
            .as_deref()
            .or(item.item.created_at.as_deref())?,
        ThreadSortKey::UpdatedAt => item
            .item
            .updated_at
            .as_deref()
            .or(item.item.created_at.as_deref())?,
        ThreadSortKey::RecencyAt => item
            .item
            .recency_at
            .as_deref()
            .or(item.item.updated_at.as_deref())
            .or(item.item.created_at.as_deref())?,
    };
    parse_cursor(&format!("{timestamp}|{}", item.item.thread_id?))
}

async fn set_thread_search_result_names(
    store: &LocalThreadStore,
    items: &mut [StoredThreadSearchResult],
    mut names: HashMap<ThreadId, String>,
    resolved_title_ids: HashSet<ThreadId>,
) -> ThreadStoreResult<()> {
    let thread_ids = items
        .iter()
        .map(|item| item.thread.thread_id)
        .collect::<HashSet<_>>();
    let mut unresolved_thread_ids = thread_ids
        .difference(&resolved_title_ids)
        .copied()
        .collect::<HashSet<_>>();
    if !thread_ids.is_empty()
        && let Some(state_db_ctx) = store.state_db().await
    {
        let titles = state_db_ctx
            .get_thread_titles(&thread_ids.iter().copied().collect::<Vec<_>>())
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("failed to read canonical search names: {error}"),
            })?;
        for (thread_id, title, first_user_message, title_is_explicit) in titles {
            if title_is_explicit {
                unresolved_thread_ids.remove(&thread_id);
                names.remove(&thread_id);
                if !title.trim().is_empty() {
                    names.insert(thread_id, title.trim().to_owned());
                }
                continue;
            }
            if let Some(title) = distinct_thread_title(&title, first_user_message.as_deref()) {
                unresolved_thread_ids.remove(&thread_id);
                names.insert(thread_id, title);
            }
        }
    }
    if !unresolved_thread_ids.is_empty()
        && let Ok(legacy_names) =
            find_thread_names_by_ids(store.config.codex_home.as_path(), &unresolved_thread_ids)
                .await
    {
        for (thread_id, title) in legacy_names {
            names.entry(thread_id).or_insert(title);
        }
    }
    for item in items {
        if !unresolved_thread_ids.contains(&item.thread.thread_id) {
            // Resolved includes authoritative clears: remove a name observed in
            // an older projection instead of only overwriting nonempty names.
            item.thread.name = names.get(&item.thread.thread_id).cloned();
        } else if let Some(title) = names.get(&item.thread.thread_id).cloned() {
            set_thread_name_from_title(&mut item.thread, title);
        }
    }
    Ok(())
}
