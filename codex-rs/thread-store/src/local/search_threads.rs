//! Local `thread/search` discovery and cursor continuation.
//!
//! Without a cursor, discovery searches the current collection and can surface
//! matching rollout or catalog errors. A bounded continuation retains excerpts
//! and their original sort positions; it rechecks current identity, logical
//! rollout location, source, and archive visibility only for candidates needed
//! to fill the requested page. Removals or moves can shorten or empty the page.
//! Use a fresh search to discover new matches and newly arising off-page errors.
//!
//! Legacy positional cursors still work. A window cursor carries a canonical
//! position for fallback after the window is exhausted, evicted, or lost on
//! restart. Fallback searches the current collection, so source changes can
//! affect ordering as with positional pagination.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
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
use crate::types::ThreadListStoragePath;

const SEARCH_RECONCILIATION_CONCURRENCY: usize = 8;
const SEARCH_HYDRATION_CONCURRENCY: usize = 8;

struct ThreadSearchItem {
    item: codex_rollout::ThreadItem,
    snippet: String,
    metadata: Option<codex_state::ThreadMetadata>,
}


const SNAPSHOT_CURSOR_PREFIX: &str = "thread-search-v1:";
// Bound first-page lookahead even when the initial content search matches a
// very large collection. Crossing the window keeps the canonical cursor.
const MAX_SNAPSHOT_ROWS: usize = 512;
const MAX_SEARCH_SNAPSHOTS: usize = 4;
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct SearchSnapshots {
    entries: Mutex<VecDeque<(ThreadId, Arc<SearchSnapshot>)>>,
}

struct SearchSnapshot {
    scope: Vec<u8>,
    storage_path: ThreadListStoragePath,
    entries: Vec<SearchSnapshotEntry>,
    /// A bounded window may end before the query does; resume via the normal
    /// canonical cursor after its last position rather than omitting results.
    has_later: bool,
    bytes: usize,
}

struct SearchSnapshotEntry {
    thread_id: ThreadId,
    path: PathBuf,
    snippet: String,
    cursor: String,
    backwards_cursor: Option<String>,
    title: Option<String>,
}

impl SearchSnapshots {
    fn insert(&self, snapshot: SearchSnapshot) -> Option<ThreadId> {
        if snapshot.bytes > MAX_SNAPSHOT_BYTES {
            return None;
        }
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut retained = entries.iter().map(|(_, snapshot)| snapshot.bytes).sum::<usize>();
        while entries.len() >= MAX_SEARCH_SNAPSHOTS || retained + snapshot.bytes > MAX_SNAPSHOT_BYTES {
            let (_, evicted) = entries.pop_front()?;
            retained -= evicted.bytes;
        }
        let id = ThreadId::new();
        entries.push_back((id, Arc::new(snapshot)));
        Some(id)
    }

    fn get(&self, id: ThreadId, offset: usize, scope: &[u8], fallback: &str) -> Option<Arc<SearchSnapshot>> {
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = entries.iter().position(|(candidate, snapshot)| {
            *candidate == id && snapshot.scope == scope && offset < snapshot.entries.len()
                && offset.checked_sub(1)
                    .and_then(|index| snapshot.entries.get(index))
                    .is_some_and(|entry| entry.cursor == fallback)
        })?;
        let entry = entries.remove(index)?;
        let snapshot = Arc::clone(&entry.1);
        entries.push_back(entry);
        Some(snapshot)
    }
}

impl SearchSnapshot {
    fn from_items(
        scope: Vec<u8>, items: &[ThreadSearchItem], has_later: bool,
        storage_path: ThreadListStoragePath, sort_key: ThreadSortKey,
        sort_direction: crate::SortDirection, canonical_created_at: bool,
    ) -> Option<Self> {
        let mut entries = Vec::with_capacity(items.len());
        let mut bytes = scope.capacity().saturating_add(std::mem::size_of::<Self>())
            .saturating_add(entries.capacity() * std::mem::size_of::<SearchSnapshotEntry>());
        for item in items {
            let thread_id = item.item.thread_id?;
            let cursor = cursor_from_thread_search_item(item, sort_key, storage_path, canonical_created_at)?;
            let backwards_cursor = backwards_search_cursor(
                &cursor, sort_direction, storage_path, canonical_created_at,
            );
            let title = item.item.title.as_deref().and_then(|title| {
                distinct_thread_title(title, item.item.first_user_message.as_deref())
            });
            let entry = SearchSnapshotEntry {
                thread_id,
                path: item.item.path.clone(),
                snippet: item.snippet.clone(),
                cursor: encode_rollout_cursor(storage_path, &cursor).ok()?,
                backwards_cursor,
                title,
            };
            bytes = bytes.saturating_add(entry.path.capacity())
                .saturating_add(entry.snippet.capacity()).saturating_add(entry.cursor.capacity())
                .saturating_add(entry.backwards_cursor.as_ref().map_or(0, String::capacity))
                .saturating_add(entry.title.as_ref().map_or(0, String::capacity));
            if bytes > MAX_SNAPSHOT_BYTES {
                return None;
            }
            entries.push(entry);
        }
        Some(Self { scope, storage_path, entries, has_later, bytes })
    }
}

fn snapshot_scope(params: &SearchThreadsParams) -> Option<Vec<u8>> {
    serde_json::to_vec(&(&params.search_term, params.sort_key, params.sort_direction, &params.allowed_sources, params.archived)).ok()
}

fn encode_snapshot_cursor(id: ThreadId, offset: usize, fallback: &str) -> String {
    format!("{SNAPSHOT_CURSOR_PREFIX}{id}:{offset}:{fallback}")
}

fn parse_snapshot_cursor(cursor: &str) -> ThreadStoreResult<Option<(ThreadId, usize, &str)>> {
    let Some(payload) = cursor.strip_prefix(SNAPSHOT_CURSOR_PREFIX) else {
        return Ok(None);
    };
    let decode = || {
        let (id, position) = payload.split_once(':')?;
        let (offset, fallback) = position.split_once(':')?;
        Some((ThreadId::from_string(id).ok()?, offset.parse::<usize>().ok()?, fallback))
    };
    let (id, offset, fallback) = decode().ok_or_else(|| ThreadStoreError::InvalidRequest {
        message: "invalid thread search cursor".into(),
    })?;
    parse_bound_cursor(fallback)?;
    Ok(Some((id, offset, fallback)))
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
    phase_started: Option<(usize, Instant)>,
    phases_us: [Option<u64>; 4],
    matched_rollouts: u64,
    reconciled_rollouts: u64,
    snapshot_hit: bool,
}

impl SearchObservation {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            phase_started: None,
            phases_us: [None; 4],
            matched_rollouts: 0,
            reconciled_rollouts: 0,
            snapshot_hit: false,
        }
    }

    fn advance(observation: &mut Option<Self>, next_phase: Option<usize>) {
        if let Some(observation) = observation {
            let now = Instant::now();
            if let Some((index, started)) = observation.phase_started {
                observation.phases_us[index] = Some(now.duration_since(started).as_micros() as u64);
            }
            observation.phase_started = next_phase.map(|index| (index, now));
        }
    }

    fn emit(mut self, result: &ThreadStoreResult<ThreadSearchPage>) {
        let failed_phase = self.phase_started.filter(|_| result.is_err()).map(|(index, _)| index);
        if let Some((index, started)) = self.phase_started {
            self.phases_us[index] = Some(started.elapsed().as_micros() as u64);
        }
        let [content_search_us, reconciliation_us, selection_us, hydration_us] = self.phases_us;
        tracing::trace!(target: "codex_storage_search_phases",
            stage = "local_thread_search", success = result.is_ok(),
            elapsed_us = self.started.elapsed().as_micros() as u64,
            content_search_us, reconciliation_us, selection_us, hydration_us, failed_phase,
            matched_rollouts = self.matched_rollouts, reconciled_rollouts = self.reconciled_rollouts,
            snapshot_hit = self.snapshot_hit,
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

    let scope = snapshot_scope(&params);
    let snapshot_cursor = params.cursor.as_deref().map(parse_snapshot_cursor).transpose()?.flatten();
    let mut position = params.cursor.as_deref();
    if let Some((id, offset, fallback)) = snapshot_cursor {
        position = Some(fallback);
        if let Some(snapshot) = scope.as_deref()
            .and_then(|scope| store.search_snapshots.get(id, offset, scope, fallback))
        {
            return continue_snapshot(store, &params, id, offset, &snapshot, observation).await;
        }
    }
    let position = position.map(str::to_owned);
    search_threads_fresh(store, params, position, scope, observation).await
}

async fn search_threads_fresh(
    store: &LocalThreadStore,
    params: SearchThreadsParams,
    position: Option<String>,
    scope: Option<Vec<u8>>,
    observation: &mut Option<SearchObservation>,
) -> ThreadStoreResult<ThreadSearchPage> {
    let search_term = params.search_term.as_str();
    let state_db = store.state_db().await;
    let mut storage_path = if state_db.is_some() {
        crate::types::ThreadListStoragePath::StateDb
    } else {
        crate::types::ThreadListStoragePath::ScanAndRepair
    };
    let cursor = position.as_deref()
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
    SearchObservation::advance(observation, Some(0));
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
    SearchObservation::advance(observation, Some(1));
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
        let mut pending = JoinSet::new();
        loop {
            while pending.len() < SEARCH_RECONCILIATION_CONCURRENCY {
                let Some(path) = paths.next() else { break };
                if let Some(observation) = observation.as_mut() {
                    observation.reconciled_rollouts += 1;
                }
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
                    (path, result)
                });
            }
            let Some(result) = pending.join_next().await else { break };
            let (path, result) = result.map_err(|error| ThreadStoreError::Internal {
                message: format!("thread search reconciliation task failed: {error}"),
            })?;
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
    matching_rollouts.retain(|path, _| !source_excluded.contains(path));
    SearchObservation::advance(observation, Some(2));
    if matching_rollouts.is_empty() {
        return Ok(ThreadSearchPage {
            items: Vec::new(),
            next_cursor: None,
            stop_refill_at_window_boundary: false,
        });
    }
    let canonical_created_at = params.sort_key == ThreadSortKey::CreatedAt
        && storage_path == ThreadListStoragePath::ScanAndRepair
        && cursor.as_ref().is_none_or(codex_rollout::Cursor::uses_canonical_created_at);
    let candidate_ids = candidate_ids.into_iter().collect::<Vec<_>>();
    let first_page_limit = params.page_size.saturating_add(1);
    let snapshot_limit = matching_rollouts.len().min(MAX_SNAPSHOT_ROWS);
    let mut has_snapshot = false;
    let select = |cursor, limit| {
        select_matching_items(store, &params, state_db.as_ref(), &rollout_config,
            storage_path, cursor, &candidate_ids, &matching_rollouts, limit)
    };
    let mut matching_items = if scope.is_some() && snapshot_limit > params.page_size {
        // The normal owner determines ordering and visibility; don't invent a
        // second sorter. Bound speculative selection and preserve the original
        // page path if gathering an optional lookahead window fails.
        match select(cursor.clone(), snapshot_limit + 1).await {
            Ok(items) => {
                has_snapshot = true;
                items
            }
            Err(error) => {
                tracing::debug!(%error, "optional thread search snapshot could not be collected");
                select(cursor, first_page_limit).await?
            }
        }
    } else {
        select(cursor, first_page_limit).await?
    };

    drop(matching_rollouts);
    let more_matches_available = matching_items.len() > params.page_size;
    let snapshot = if more_matches_available && has_snapshot {
        let window_len = matching_items.len().min(snapshot_limit);
        scope.and_then(|scope| SearchSnapshot::from_items(
            scope, &matching_items[..window_len], matching_items.len() > window_len,
            storage_path, params.sort_key, params.sort_direction, canonical_created_at,
        ))
    } else {
        None
    };
    matching_items.truncate(params.page_size);
    let next_cursor = if more_matches_available {
        Some(
            matching_items
                .last()
                .and_then(|item| {
                    cursor_from_thread_search_item(item, params.sort_key, storage_path, canonical_created_at)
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
    SearchObservation::advance(observation, Some(3));

    let (names, resolved_title_ids) =
        thread_item_titles(matching_items.iter().map(|item| &item.item));
    let mut items = Vec::with_capacity(matching_items.len());
    let mut next = matching_items.into_iter().enumerate();
    let mut pending = JoinSet::new();
    loop {
        while pending.len() < SEARCH_HYDRATION_CONCURRENCY {
            let Some((position, item)) = next.next() else { break };
            let store = store.clone();
            let sort_key = params.sort_key;
            let sort_direction = params.sort_direction;
            pending.spawn(async move {
                let item = hydrate_search_item(&store, item, sort_key, sort_direction, storage_path, canonical_created_at).await;
                (position, item)
            });
        }
        let Some(result) = pending.join_next().await else { break };
        let (position, item) = result.map_err(|error| ThreadStoreError::Internal {
            message: format!("thread search hydration task failed: {error}"),
        })?;
        items.push((position, item));
    }
    items.sort_unstable_by_key(|(position, _)| *position);
    let mut items = items.into_iter().map(|(_, item)| item).collect::<ThreadStoreResult<Vec<_>>>()?;
    set_thread_search_result_names(store, &mut items, names, resolved_title_ids).await?;
    let next_cursor = if let (Some(snapshot), Some(legacy)) = (snapshot, next_cursor.as_ref()) {
        store.search_snapshots.insert(snapshot)
            .map(|id| encode_snapshot_cursor(id, params.page_size, legacy))
            .or(next_cursor)
    } else {
        next_cursor
    };
    SearchObservation::advance(observation, None);

    Ok(ThreadSearchPage {
        items,
        next_cursor,
        stop_refill_at_window_boundary: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn select_matching_items(
    store: &LocalThreadStore,
    params: &SearchThreadsParams,
    state_db: Option<&codex_rollout::StateDbHandle>,
    rollout_config: &RolloutConfig,
    storage_path: ThreadListStoragePath,
    mut page_cursor: Option<codex_rollout::Cursor>,
    candidate_ids: &[ThreadId],
    matching_rollouts: &HashMap<PathBuf, Option<String>>,
    limit: usize,
) -> ThreadStoreResult<Vec<ThreadSearchItem>> {
    let scan_page_size = limit.min(2048);
    let mut matching_items = Vec::new();
    // The optional window and ordinary-page fallback share one discovery
    // map. Track only rows we consume instead of copying the matching set.
    let mut consumed_paths = HashSet::new();

    loop {
        let bound_cursor = page_cursor.map(|position| BoundThreadListCursor {
            storage_path,
            position,
        });
        let (page, mut state_metadata) =
            if storage_path == crate::types::ThreadListStoragePath::ScanAndRepair {
                let matches_path = |path: &std::path::Path| {
                    let logical_path = codex_rollout::plain_rollout_path(path);
                    matching_rollouts.contains_key(&logical_path)
                        && !consumed_paths.contains(&logical_path)
                };
                let page = RolloutRecorder::list_matching_rollouts(
                    state_db.cloned(),
                    rollout_config,
                    limit,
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
                    state_db.map(Arc::as_ref),
                    &store.config.codex_home,
                    scan_page_size,
                    bound_cursor.as_ref().map(|cursor| &cursor.position),
                    params.sort_key,
                    params.sort_direction,
                    &params.allowed_sources,
                    params.archived,
                    candidate_ids,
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
            let Some(snippet) = matching_rollouts
                .get(logical_path.as_path())
                .and_then(Option::as_ref)
            else {
                continue;
            };
            if !consumed_paths.insert(logical_path) {
                continue;
            }
            let metadata = item
                .thread_id
                .and_then(|id| state_metadata.remove(&id));
            matching_items.push(ThreadSearchItem {
                item,
                snippet: snippet.clone(),
                metadata,
            });
            if matching_items.len() >= limit {
                break;
            }
        }
        page_cursor = page.next_cursor;
        if matching_items.len() >= limit
            || consumed_paths.len() == matching_rollouts.len()
            || page_cursor.is_none()
        {
            break;
        }
    }

    Ok(matching_items)
}


async fn continue_snapshot(
    store: &LocalThreadStore,
    params: &SearchThreadsParams,
    id: ThreadId,
    offset: usize,
    snapshot: &Arc<SearchSnapshot>,
    observation: &mut Option<SearchObservation>,
) -> ThreadStoreResult<ThreadSearchPage> {
    let mut items = Vec::new();
    let mut names = HashMap::new();
    let mut resolved = HashSet::new();
    let mut last_offset = offset;
    let mut inspected = offset;
    if let Some(observation) = observation.as_mut() {
        observation.snapshot_hit = true;
    }
    SearchObservation::advance(observation, Some(3));
    let allowed_sources: Arc<[_]> = params.allowed_sources.clone().into();
    let archived = params.archived;
    while items.len() < params.page_size && inspected < snapshot.entries.len() {
        // Only hydrate candidates eligible for this page. A batch contains at
        // most the number of vacant slots, so a slow off-page row can't delay it.
        let count = (params.page_size - items.len()).min(SEARCH_HYDRATION_CONCURRENCY)
            .min(snapshot.entries.len() - inspected);
        let mut pending = JoinSet::new();
        for index in inspected..inspected + count {
            let snapshot = Arc::clone(snapshot);
            let store = store.clone();
            let allowed_sources = Arc::clone(&allowed_sources);
            pending.spawn(async move {
                let result = hydrate_snapshot_entry(
                    &store, &snapshot.entries[index], archived, &allowed_sources, snapshot.storage_path,
                ).await;
                (index, result)
            });
        }
        let mut batch = Vec::with_capacity(count);
        while let Some(result) = pending.join_next().await {
            batch.push(result.map_err(|error| ThreadStoreError::Internal {
                message: format!("thread search snapshot hydration task failed: {error}"),
            })?);
        }
        batch.sort_unstable_by_key(|(index, _)| *index);
        for (index, item) in batch {
            if let Some(item) = item? {
                let entry = &snapshot.entries[index];
                if let Some(title) = &entry.title {
                    resolved.insert(entry.thread_id);
                    names.insert(entry.thread_id, title.clone());
                }
                items.push(item);
                last_offset = index + 1;
            }
        }
        inspected += count;
    }

    // Do not open a later page's files for lookahead. A continuation can
    // legitimately be empty if its remaining members become invisible.
    let mut next_cursor = (inspected < snapshot.entries.len()).then(|| {
        encode_snapshot_cursor(id, last_offset, &snapshot.entries[last_offset - 1].cursor)
    });
    let stop_refill_at_window_boundary = next_cursor.is_none() && snapshot.has_later;
    if stop_refill_at_window_boundary {
        // Even an empty retained page must stop at the window boundary.
        // The next request can discover beyond it using the canonical cursor.
        next_cursor = snapshot.entries.last().map(|entry| entry.cursor.clone());
    }
    set_thread_search_result_names(store, &mut items, names, resolved).await?;
    SearchObservation::advance(observation, None);
    Ok(ThreadSearchPage {
        items,
        next_cursor,
        stop_refill_at_window_boundary,
    })
}

async fn hydrate_snapshot_entry(
    store: &LocalThreadStore,
    entry: &SearchSnapshotEntry,
    archived: bool,
    allowed_sources: &[codex_protocol::protocol::SessionSource],
    storage_path: ThreadListStoragePath,
) -> ThreadStoreResult<Option<StoredThreadSearchResult>> {
    let Some((path, metadata)) = super::search_visibility::revalidate(
        store, entry.thread_id, &entry.path, archived, allowed_sources, storage_path,
    ).await? else { return Ok(None) };
    let thread = if let Some(metadata) = metadata {
        super::read_thread::stored_thread_from_sqlite_metadata_with_name(store, metadata, None).await
    } else {
        super::read_thread::read_thread_for_search(store, path).await
    };
    let thread = match thread {
        Ok(thread) => thread,
        Err(ThreadStoreError::ThreadNotFound { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    // A reader can re-resolve a concurrent move. Never emit the cached excerpt
    // under a different identity, logical location or visibility.
    if thread.thread_id != entry.thread_id
        || thread.archived_at.is_some() != archived
        || (!allowed_sources.is_empty() && !allowed_sources.contains(&thread.source))
        || thread.rollout_path.as_ref().is_none_or(|path| {
            codex_utils_absolute_path::normalize_for_native_workdir(codex_rollout::plain_rollout_path(path))
                != codex_utils_absolute_path::normalize_for_native_workdir(codex_rollout::plain_rollout_path(&entry.path))
        })
    {
        return Ok(None);
    }
    Ok(Some(StoredThreadSearchResult {
        thread,
        snippet: entry.snippet.clone(),
        backwards_cursor: entry.backwards_cursor.clone(),
    }))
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
    canonical_created_at: bool,
) -> ThreadStoreResult<StoredThreadSearchResult> {
    let backwards_cursor = cursor_from_thread_search_item(&item, sort_key, storage_path, canonical_created_at)
        .and_then(|cursor| backwards_search_cursor(&cursor, sort_direction, storage_path, canonical_created_at));
    let thread = if let Some(metadata) = item.metadata {
        super::read_thread::stored_thread_from_sqlite_metadata_with_name(store, metadata, None)
            .await?
    } else {
        super::read_thread::read_thread_for_search(store, item.item.path).await?
    };
    Ok(StoredThreadSearchResult {
        thread,
        snippet: item.snippet,
        backwards_cursor,
    })
}

fn backwards_search_cursor(
    cursor: &codex_rollout::Cursor, sort_direction: crate::SortDirection,
    storage_path: ThreadListStoragePath, canonical_created_at: bool,
) -> Option<String> {
    let ts = cursor.timestamp();
    let timestamp = chrono::DateTime::from_timestamp(ts.unix_timestamp(), ts.nanosecond())?;
    let position = super::list_threads::backwards_cursor_position(timestamp, sort_direction)?;
    let position = if canonical_created_at {
        format!("{}{position}", codex_rollout::Cursor::CANONICAL_CREATED_AT_PREFIX)
    } else {
        position
    };
    Some(super::list_threads::bind_cursor(storage_path, &position))
}

fn cursor_from_thread_search_item(
    item: &ThreadSearchItem,
    sort_key: ThreadSortKey,
    storage_path: crate::types::ThreadListStoragePath,
    canonical_created_at: bool,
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
    if sort_key == ThreadSortKey::CreatedAt
        && storage_path == crate::types::ThreadListStoragePath::ScanAndRepair
    {
        return item.item.created_at_scan_cursor(canonical_created_at);
    }
    let timestamp = match sort_key {
        ThreadSortKey::CreatedAt => item.item.created_at.as_deref()?,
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
