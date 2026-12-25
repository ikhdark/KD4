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

mod result_window;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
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
use super::search_visibility::search_collection;
use crate::SearchThreadsParams;
use crate::SortDirection;
use crate::StoredThreadSearchResult;
use crate::ThreadSearchPage;
use crate::ThreadSortKey;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
pub(super) use result_window::SearchSnapshots;
use result_window::SearchSnapshot;
use result_window::continue_snapshot;
use result_window::encode_snapshot_cursor;
use result_window::parse_snapshot_cursor;
use result_window::snapshot_scope;

const SEARCH_IDENTITY_CONCURRENCY: usize = 8;

struct ThreadSearchItem {
    metadata: ThreadMetadata,
    path: PathBuf,
    snippet: String,
}

struct ContentMatch {
    thread_id: ThreadId,
    snippet: String,
}

// Bound first-page lookahead even when the initial content search matches a
// very large collection. Crossing the window keeps the canonical cursor.
const MAX_SNAPSHOT_ROWS: usize = 512;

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
    rollout_cursor(metadata.sort_anchor(sort_key))
}

fn rollout_cursor(anchor: codex_state::Anchor) -> ThreadStoreResult<Cursor> {
    Cursor::try_from(anchor).map_err(|error| ThreadStoreError::Internal {
        message: format!("failed to construct thread search cursor: {error}"),
    })
}
