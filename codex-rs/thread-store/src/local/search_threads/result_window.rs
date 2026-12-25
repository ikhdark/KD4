//! Owns the retained window of search results behind a continuation cursor.

use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::ThreadId;
use codex_state::StateRuntime;
use tokio::task::JoinSet;

use crate::SearchThreadsParams;
use crate::SortDirection;
use crate::StoredThreadSearchResult;
use crate::ThreadSearchPage;
use crate::ThreadSortKey;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::SearchObservation;
use super::ThreadSearchItem;
use super::backwards_search_cursor;
use super::cursor_for_metadata;
use super::project_search_result;
use super::super::list_threads::encode_rollout_cursor;
use super::super::list_threads::parse_bound_cursor;
use super::super::search_visibility::revalidate;

const SEARCH_HYDRATION_CONCURRENCY: usize = 8;

const SNAPSHOT_CURSOR_PREFIX: &str = "thread-search-v1:";

const MAX_SEARCH_SNAPSHOTS: usize = 4;

const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(in crate::local) struct SearchSnapshots {
    entries: Mutex<VecDeque<(ThreadId, Arc<SearchSnapshot>)>>,
}

pub(super) struct SearchSnapshot {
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
    pub(super) fn insert(&self, snapshot: SearchSnapshot) -> Option<ThreadId> {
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

    pub(super) fn get(&self, id: ThreadId, offset: usize, scope: &[u8], fallback: &str) -> Option<Arc<SearchSnapshot>> {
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
    pub(super) fn from_items(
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

pub(super) fn snapshot_scope(params: &SearchThreadsParams) -> Option<Vec<u8>> {
    serde_json::to_vec(&(&params.search_term, params.sort_key, params.sort_direction, &params.allowed_sources, params.archived)).ok()
}

pub(super) fn encode_snapshot_cursor(id: ThreadId, offset: usize, fallback: &str) -> String {
    format!("{SNAPSHOT_CURSOR_PREFIX}{id}:{offset}:{fallback}")
}

pub(super) fn parse_snapshot_cursor(cursor: &str) -> ThreadStoreResult<Option<(ThreadId, usize, &str)>> {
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn continue_snapshot(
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
