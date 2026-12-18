//! Local `thread/search` discovery and cursor continuation.
//!
//! Without a cursor, discovery searches the current collection and can surface
//! matching rollout or index errors. A bounded continuation retains excerpts
//! and their original sort positions; it rechecks current identity, logical
//! rollout location, source, and archive visibility only for candidates needed
//! to fill the requested page. Removals or moves can shorten or empty the page.
//! Use a fresh search to discover new matches and newly arising off-page errors.
//!
//! A window cursor carries an indexed
//! position for fallback after the window is exhausted, evicted, or lost on
//! restart. Fallback searches the current collection, so source changes can
//! affect ordering as with positional pagination.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use codex_install_context::InstallContext;
use codex_protocol::ThreadId;
use codex_rollout::Cursor;
use codex_rollout::RolloutSearchQuery;
use codex_rollout::state_integration::list_search_threads_db;
use codex_state::StateRuntime;
use codex_state::ThreadMetadata;
use tokio::task::JoinSet;

use super::LocalThreadStore;
use super::list_threads::backwards_cursor_position;
use super::list_threads::bind_cursor;
use super::list_threads::encode_rollout_cursor;
use super::list_threads::parse_bound_cursor;
use super::thread_index::require_thread_index;
use super::thread_index::stored_thread_from_index;
use super::search_visibility::content_thread_id;
use super::search_visibility::logical_search_path;
use super::search_visibility::revalidate;
use super::search_visibility::search_collection;
use crate::SearchThreadsParams;
use crate::SortDirection;
use crate::StoredThreadSearchResult;
use crate::ThreadSearchPage;
use crate::ThreadSortKey;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

const SEARCH_IDENTITY_CONCURRENCY: usize = 8;
const SEARCH_HYDRATION_CONCURRENCY: usize = 8;

struct ThreadSearchItem {
    metadata: ThreadMetadata,
    path: PathBuf,
    snippet: String,
}

struct ContentMatch {
    thread_id: ThreadId,
    snippet: String,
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
        scope: Vec<u8>,
        items: &[ThreadSearchItem],
        has_later: bool,
        sort_key: ThreadSortKey,
        sort_direction: SortDirection,
    ) -> Option<Self> {
        let mut entries = Vec::with_capacity(items.len());
        let mut bytes = scope.capacity().saturating_add(std::mem::size_of::<Self>())
            .saturating_add(entries.capacity() * std::mem::size_of::<SearchSnapshotEntry>());
        for item in items {
            let cursor = cursor_for_metadata(&item.metadata, sort_key).ok()?;
            let entry = SearchSnapshotEntry {
                thread_id: item.metadata.id,
                path: item.path.clone(),
                snippet: item.snippet.clone(),
                cursor: encode_rollout_cursor(&cursor).ok()?,
                backwards_cursor: backwards_search_cursor(&cursor, sort_direction),
            };
            bytes = bytes.saturating_add(entry.path.capacity())
                .saturating_add(entry.snippet.capacity()).saturating_add(entry.cursor.capacity())
                .saturating_add(entry.backwards_cursor.as_ref().map_or(0, String::capacity));
            if bytes > MAX_SNAPSHOT_BYTES {
                return None;
            }
            entries.push(entry);
        }
        Some(Self { scope, entries, has_later, bytes })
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
    identity_candidates: u64,
    snapshot_hit: bool,
}

impl SearchObservation {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            phase_started: None,
            phases_us: [None; 4],
            matched_rollouts: 0,
            identity_candidates: 0,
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
        let [content_search_us, identity_us, selection_us, hydration_us] = self.phases_us;
        tracing::trace!(target: "codex_storage_search_phases",
            stage = "local_thread_search", success = result.is_ok(),
            elapsed_us = self.started.elapsed().as_micros() as u64,
            content_search_us, identity_us, selection_us, hydration_us, failed_phase,
            matched_rollouts = self.matched_rollouts, identity_candidates = self.identity_candidates,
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
            let runtime = require_thread_index(store).await?;
            let collection = search_collection(&store.config.codex_home, params.archived)?;
            return continue_snapshot(
                runtime, collection, &params, id, offset, &snapshot, observation,
            )
            .await;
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
    let cursor = position.as_deref().map(parse_bound_cursor).transpose()?;
    let runtime = require_thread_index(store).await?;
    let (rg_command, rg_lease) = InstallContext::current()
        .rg_command_for_launch()
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to verify bundled ripgrep: {err}"),
        })?;
    let query = RolloutSearchQuery::new(search_term).map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to prepare rollout search: {err}"),
    })?;
    SearchObservation::advance(observation, Some(0));
    let matching_rollouts = query
        .search_matches(
            rg_command.as_path(),
            store.config.codex_home.as_path(),
            params.archived,
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to search rollout contents: {err}"),
        })?;
    drop(rg_lease);
    SearchObservation::advance(observation, Some(1));
    if let Some(observation) = observation.as_mut() {
        observation.matched_rollouts = matching_rollouts.len() as u64;
    }
    let collection = search_collection(&store.config.codex_home, params.archived)?;
    let (matches, candidate_ids) =
        verify_content_matches(matching_rollouts, collection, observation).await?;
    SearchObservation::advance(observation, Some(2));
    if matches.is_empty() {
        return Ok(ThreadSearchPage {
            items: Vec::new(),
            next_cursor: None,
            stop_refill_at_window_boundary: false,
        });
    }

    let first_page_limit = params.page_size.saturating_add(1);
    let snapshot_limit = matches.len().min(MAX_SNAPSHOT_ROWS);
    let mut has_snapshot = false;
    let select = |cursor, limit| {
        select_matching_items(&runtime, &params, cursor, &candidate_ids, &matches, limit)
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

    drop(matches);
    let more_matches_available = matching_items.len() > params.page_size;
    let snapshot = if more_matches_available && has_snapshot {
        let window_len = matching_items.len().min(snapshot_limit);
        scope.and_then(|scope| SearchSnapshot::from_items(
            scope, &matching_items[..window_len], matching_items.len() > window_len,
            params.sort_key, params.sort_direction,
        ))
    } else {
        None
    };
    matching_items.truncate(params.page_size);
    let next_cursor = if more_matches_available {
        let item = matching_items.last().ok_or_else(|| ThreadStoreError::Internal {
            message: "failed to construct required thread search cursor".to_string(),
        })?;
        let cursor = cursor_for_metadata(&item.metadata, params.sort_key)?;
        Some(encode_rollout_cursor(&cursor)?)
    } else {
        None
    };
    SearchObservation::advance(observation, Some(3));

    let mut items = Vec::with_capacity(matching_items.len());
    for item in matching_items {
        let backwards_cursor = cursor_for_metadata(&item.metadata, params.sort_key)
            .ok()
            .and_then(|cursor| backwards_search_cursor(&cursor, params.sort_direction));
        items.push(project_search_result(item.metadata, item.snippet, backwards_cursor));
    }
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

async fn verify_content_matches(
    matching_rollouts: HashMap<PathBuf, Option<String>>,
    collection: PathBuf,
    observation: &mut Option<SearchObservation>,
) -> ThreadStoreResult<(HashMap<PathBuf, ContentMatch>, Vec<ThreadId>)> {
    // Raw hits outside conversation text have no returnable excerpt.
    let mut rollouts = matching_rollouts
        .into_iter()
        .filter_map(|(path, snippet)| Some((path, snippet?)));
    let collection = Arc::new(collection);
    let mut matches = HashMap::new();
    let mut candidate_ids = HashSet::new();
    let mut pending = JoinSet::new();
    loop {
        while pending.len() < SEARCH_IDENTITY_CONCURRENCY {
            let Some((path, snippet)) = rollouts.next() else { break };
            if let Some(observation) = observation.as_mut() {
                observation.identity_candidates += 1;
            }
            let collection = Arc::clone(&collection);
            pending.spawn(async move {
                let path = logical_search_path(&path)?;
                let id = content_thread_id(&collection, &path).await?;
                Ok::<_, ThreadStoreError>(
                    id.map(|thread_id| (path, ContentMatch { thread_id, snippet })),
                )
            });
        }
        let Some(result) = pending.join_next().await else { break };
        if let Some((path, hit)) = result.map_err(|error| ThreadStoreError::Internal {
            message: format!("thread search content identity task failed: {error}"),
        })?? {
            candidate_ids.insert(hit.thread_id);
            matches.insert(path, hit);
        }
    }
    Ok((matches, candidate_ids.into_iter().collect()))
}

async fn select_matching_items(
    runtime: &StateRuntime,
    params: &SearchThreadsParams,
    mut cursor: Option<Cursor>,
    candidate_ids: &[ThreadId],
    matches: &HashMap<PathBuf, ContentMatch>,
    limit: usize,
) -> ThreadStoreResult<Vec<ThreadSearchItem>> {
    let page_size = limit.min(2048);
    let mut items = Vec::new();
    let mut selected_ids = HashSet::new();
    loop {
        let page = list_search_threads_db(
            runtime,
            page_size,
            cursor.as_ref(),
            params.sort_key,
            params.sort_direction,
            &params.allowed_sources,
            params.archived,
            candidate_ids,
        )
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: format!("failed to list thread search candidates: {error}"),
        })?;
        for metadata in page.items {
            let path = logical_search_path(&metadata.rollout_path)?;
            let Some(hit) = matches.get(&path).filter(|hit| hit.thread_id == metadata.id) else {
                continue;
            };
            if !selected_ids.insert(metadata.id) {
                continue;
            }
            items.push(ThreadSearchItem {
                metadata,
                path,
                snippet: hit.snippet.clone(),
            });
            if items.len() >= limit || items.len() == candidate_ids.len() {
                return Ok(items);
            }
        }
        // Even if no excerpt belongs to a row on this page, resume from the
        // index's last inspected position to avoid skipping eligible matches.
        let Some(anchor) = page.next_anchor else { return Ok(items) };
        cursor = Some(rollout_cursor(anchor)?);
    }
}

#[allow(clippy::too_many_arguments)]
async fn continue_snapshot(
    runtime: codex_rollout::StateDbHandle,
    collection: PathBuf,
    params: &SearchThreadsParams,
    id: ThreadId,
    offset: usize,
    snapshot: &Arc<SearchSnapshot>,
    observation: &mut Option<SearchObservation>,
) -> ThreadStoreResult<ThreadSearchPage> {
    let mut items = Vec::new();
    let mut last_offset = offset;
    let mut inspected = offset;
    if let Some(observation) = observation.as_mut() {
        observation.snapshot_hit = true;
    }
    SearchObservation::advance(observation, Some(3));
    let allowed_sources: Arc<[_]> = params.allowed_sources.clone().into();
    let archived = params.archived;
    let collection = Arc::new(collection);
    while items.len() < params.page_size && inspected < snapshot.entries.len() {
        // Only hydrate candidates eligible for this page. A batch contains at
        // most the number of vacant slots, so a slow off-page row can't delay it.
        let count = (params.page_size - items.len()).min(SEARCH_HYDRATION_CONCURRENCY)
            .min(snapshot.entries.len() - inspected);
        let mut pending = JoinSet::new();
        for index in inspected..inspected + count {
            let snapshot = Arc::clone(snapshot);
            let allowed_sources = Arc::clone(&allowed_sources);
            let runtime = Arc::clone(&runtime);
            let collection = Arc::clone(&collection);
            pending.spawn(async move {
                let result = hydrate_snapshot_entry(
                    &runtime, &collection, &snapshot.entries[index], archived, &allowed_sources,
                )
                .await;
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
    SearchObservation::advance(observation, None);
    Ok(ThreadSearchPage {
        items,
        next_cursor,
        stop_refill_at_window_boundary,
    })
}

async fn hydrate_snapshot_entry(
    runtime: &StateRuntime,
    collection: &Path,
    entry: &SearchSnapshotEntry,
    archived: bool,
    allowed_sources: &[codex_protocol::protocol::SessionSource],
) -> ThreadStoreResult<Option<StoredThreadSearchResult>> {
    let Some(metadata) = revalidate(
        runtime, collection, entry.thread_id, &entry.path, archived, allowed_sources,
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(project_search_result(
        metadata,
        entry.snippet.clone(),
        entry.backwards_cursor.clone(),
    )))
}

fn project_search_result(
    metadata: ThreadMetadata,
    snippet: String,
    backwards_cursor: Option<String>,
) -> StoredThreadSearchResult {
    StoredThreadSearchResult {
        thread: stored_thread_from_index(metadata),
        snippet,
        backwards_cursor,
    }
}

fn backwards_search_cursor(cursor: &Cursor, sort_direction: SortDirection) -> Option<String> {
    let ts = cursor.timestamp();
    let timestamp = chrono::DateTime::from_timestamp(ts.unix_timestamp(), ts.nanosecond())?;
    let position = backwards_cursor_position(timestamp, sort_direction)?;
    Some(bind_cursor(&position))
}

fn cursor_for_metadata(
    metadata: &ThreadMetadata,
    sort_key: ThreadSortKey,
) -> ThreadStoreResult<Cursor> {
    let ts = match sort_key {
        ThreadSortKey::CreatedAt => metadata.created_at,
        ThreadSortKey::UpdatedAt => metadata.updated_at,
        ThreadSortKey::RecencyAt => metadata.recency_at,
    };
    rollout_cursor(codex_state::Anchor {
        ts,
        id: Some(metadata.id),
    })
}

fn rollout_cursor(anchor: codex_state::Anchor) -> ThreadStoreResult<Cursor> {
    Cursor::try_from(anchor).map_err(|error| ThreadStoreError::Internal {
        message: format!("failed to construct thread search cursor: {error}"),
    })
}
