use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Instant;
use std::time::SystemTime;

use codex_app_server_protocol::ThreadHistoryBuilder;
use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_app_server_protocol::ThreadHistoryTurnChange;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SortDirection;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::RolloutRecorder;
use codex_rollout::is_persisted_rollout_item;
use codex_rollout::persisted_rollout_items;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use super::LocalThreadStore;
use crate::ItemPage;
use crate::ListItemsParams;
use crate::ListTurnsParams;
use crate::LoadThreadHistoryParams;
use crate::StoredThreadItem;
use crate::StoredTurn;
use crate::StoredTurnError;
use crate::StoredTurnItemsView;
use crate::StoredTurnStatus;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::TurnPage;

pub(super) type SharedLocalThreadProjection = Arc<LocalThreadProjectionEntry>;

/// Projections of threads without a live writer are cached only so consecutive pages avoid
/// reloading history; each holds the thread's materialized history twice.
const MAX_UNLOADED_PROJECTIONS: usize = 4;

pub(super) struct LocalThreadProjectionEntry {
    state: Arc<Mutex<LocalThreadProjection>>,
    operation_gate: Arc<Semaphore>,
    source_version: Mutex<Option<(PathBuf, u64, Option<SystemTime>)>>,
    payload_versions: Mutex<Vec<codex_rollout::PayloadDependencyVersion>>,
    /// Source version whose last unloaded read had reconstruction gaps.
    gap_source_version: Mutex<Option<(PathBuf, u64, Option<SystemTime>)>>,
    gap_retry_after: Mutex<Option<Instant>>,
    last_unloaded_read: StdMutex<Option<Instant>>,
}

struct ProjectedItem {
    item: ThreadItem,
    ordinal: u64,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ProjectedItemKey {
    turn_id: String,
    item_id: String,
}

#[derive(Default)]
struct ProjectedTurn {
    metadata: Option<ThreadHistoryTurnChange>,
    items: Vec<ProjectedItem>,
    item_indexes: HashMap<String, usize>,
}

pub(super) struct LocalThreadProjection {
    builder: ThreadHistoryBuilder,
    initialized: bool,
    deferred: Option<DeferredHistory>,
    source_partial: bool,
    turn_order: Vec<String>,
    turn_positions: HashMap<String, usize>,
    turns: HashMap<String, ProjectedTurn>,
    item_order: Vec<ProjectedItemKey>,
    item_positions: HashMap<ProjectedItemKey, usize>,
    next_item_ordinal: u64,
    pending_items: Vec<RolloutItem>,
}

impl Default for LocalThreadProjection {
    fn default() -> Self {
        Self {
            builder: ThreadHistoryBuilder::new(),
            initialized: false,
            deferred: None,
            source_partial: false,
            turn_order: Vec::new(),
            turn_positions: HashMap::new(),
            turns: HashMap::new(),
            item_order: Vec::new(),
            item_positions: HashMap::new(),
            next_item_ordinal: 0,
            pending_items: Vec::new(),
        }
    }
}

/// A private, delete-on-close replay log for a writer that has not yet been
/// paged. It records exactly the projection's seed and acknowledged batches,
/// not the recorder's physical length (which may include uncommitted items).
struct DeferredHistory {
    home: PathBuf,
    unspilled_seed: Option<Arc<Vec<RolloutItem>>>,
    spill: Option<ProjectionSpill>,
}

struct ProjectionSpill {
    file: File,
    seed_end: u64,
    committed_end: u64,
}

impl DeferredHistory {
    fn spill_seed(&mut self) -> io::Result<()> {
        if self.spill.is_none() {
            let mut file = tempfile::tempfile_in(&self.home)?;
            let seed_end = write_projection_spill(
                &mut file,
                0,
                self.unspilled_seed.as_deref().map_or(&[], Vec::as_slice),
            )?;
            self.spill = Some(ProjectionSpill { file, seed_end, committed_end: seed_end });
            self.unspilled_seed = None;
        }
        Ok(())
    }

    fn append_committed(&mut self, items: &[RolloutItem]) -> io::Result<()> {
        self.spill_seed()?;
        let spill = self.spill.as_mut().expect("spill_seed publishes the replay log");
        // A write or flush can fail after writing a partial record. Publish the
        // new bound only after the complete batch; retries overwrite that tail.
        spill.committed_end = write_projection_spill(&mut spill.file, spill.committed_end, items)?;
        Ok(())
    }

    fn materialize(&mut self) -> ThreadStoreResult<LocalThreadProjection> {
        let mut replacement = LocalThreadProjection::default();
        if let Some(spill) = &mut self.spill {
            let seed = read_projection_spill(&mut spill.file, 0, spill.seed_end)
                .map_err(projection_spill_error)?;
            replacement.initialize(Cow::Owned(seed))?;
            let committed = read_projection_spill(&mut spill.file, spill.seed_end, spill.committed_end)
                .map_err(projection_spill_error)?;
            replacement.apply_persisted_items(&committed)?;
        } else {
            let seed: &[RolloutItem] = self.unspilled_seed.as_deref().map_or(&[], Vec::as_slice);
            replacement.initialize(Cow::Borrowed(seed))?;
        }
        Ok(replacement)
    }
}

fn write_projection_spill(file: &mut File, start: u64, items: &[RolloutItem]) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start))?;
    let mut writer = BufWriter::new(file);
    for item in items {
        let record = serde_json::to_vec(item)?;
        // The live item may be representable in memory but not readable with
        // the canonical decoder (for example, nested JSON over its limit).
        // Keep such items on the in-memory projection path.
        let _: RolloutItem = serde_json::from_slice(&record)?;
        writer.write_all(&record)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    writer.get_mut().stream_position()
}

fn read_projection_spill(file: &mut File, start: u64, end: u64) -> io::Result<Vec<RolloutItem>> {
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end - start));
    let mut items = Vec::new();
    let mut record = Vec::new();
    let mut remaining = end - start;
    while remaining != 0 {
        record.clear();
        let read = reader.read_until(b'\n', &mut record)?;
        if record.last() != Some(&b'\n') {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated projection replay"));
        }
        remaining -= read as u64;
        items.push(serde_json::from_slice(&record)?);
    }
    Ok(items)
}

fn projection_spill_error(error: io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to read deferred projection replay: {error}"),
    }
}

impl LocalThreadProjection {
    fn initialize(&mut self, items: Cow<'_, [RolloutItem]>) -> ThreadStoreResult<()> {
        let mut replacement = Self::default();
        replacement.source_partial = codex_rollout::ensure_rollout_source_integrity(&items).is_err();
        let should_persist =
            |item: &RolloutItem| is_persisted_rollout_item(item, ThreadHistoryMode::Legacy);
        let persisted_items = match items {
            Cow::Owned(mut items) => {
                items.retain(should_persist);
                Cow::Owned(items)
            }
            Cow::Borrowed(items) if items.iter().all(should_persist) => Cow::Borrowed(items),
            Cow::Borrowed(items) => {
                Cow::Owned(persisted_rollout_items(items, ThreadHistoryMode::Legacy))
            }
        };
        replacement.apply_persisted_items(&persisted_items)?;
        replacement.initialized = true;
        *self = replacement;
        Ok(())
    }

    fn apply_persisted_items(&mut self, items: &[RolloutItem]) -> ThreadStoreResult<()> {
        self.source_partial |= codex_rollout::ensure_rollout_source_integrity(items).is_err();
        if items.is_empty() {
            return Ok(());
        }
        let changes = self.builder.handle_rollout_items_with_changes(items);
        self.apply_changes(changes)
    }

    fn apply_changes(&mut self, changes: ThreadHistoryChangeSet) -> ThreadStoreResult<()> {
        let mut rebuild_from_turn: Option<usize> = None;
        if !changes.removed_turn_ids.is_empty() {
            let removed = changes.removed_turn_ids.into_iter().collect::<HashSet<_>>();
            for turn_id in &removed {
                self.turns.remove(turn_id);
            }
            self.turn_order.retain(|turn_id| !removed.contains(turn_id));
            self.turn_positions.clear();
            self.turn_positions.extend(
                self.turn_order
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(position, turn_id)| (turn_id, position)),
            );
            self.item_order.clear();
            self.item_positions.clear();
            rebuild_from_turn = Some(0);
        }

        // New turn positions follow the reducer's turn creation order, even
        // when a turn has no items. Keep item changes in first-change order
        // so new item ordinals stay stable.
        for change in changes.changed_turns {
            let turn_id = change.turn_id.clone();
            self.ensure_turn(turn_id.as_str());
            self.turns
                .get_mut(&turn_id)
                .ok_or_else(|| projection_invariant_error("projected turn was not inserted"))?
                .metadata = Some(change);
        }

        for change in changes.changed_items {
            let turn_id = change.turn_id;
            self.ensure_turn(turn_id.as_str());
            let item_key = change.item.id().to_string();
            let existing_index = self
                .turns
                .get(&turn_id)
                .and_then(|turn| turn.item_indexes.get(&item_key).copied());
            if let Some(index) = existing_index {
                let turn = self
                    .turns
                    .get_mut(&turn_id)
                    .ok_or_else(|| projection_invariant_error("projected turn was not inserted"))?;
                let item = turn.items.get_mut(index).ok_or_else(|| {
                    projection_invariant_error("projected item index is out of bounds")
                })?;
                item.item = change.item;
            } else {
                let ordinal = self.next_item_ordinal;
                self.next_item_ordinal = self.next_item_ordinal.saturating_add(1);
                {
                    let turn = self.turns.get_mut(&turn_id).ok_or_else(|| {
                        projection_invariant_error("projected turn was not inserted")
                    })?;
                    let index = turn.items.len();
                    turn.item_indexes.insert(item_key.clone(), index);
                    turn.items.push(ProjectedItem {
                        item: change.item,
                        ordinal,
                    });
                }
                let turn_position = self.turn_positions[&turn_id];
                if let Some(first) = &mut rebuild_from_turn {
                    *first = (*first).min(turn_position);
                } else if self
                    .item_order
                    .last()
                    .is_some_and(|last| self.turn_positions[&last.turn_id] > turn_position)
                {
                    // Keep the append fast path, but rebuild a late batch's
                    // affected suffix only once, after assigning item ordinals.
                    rebuild_from_turn = Some(turn_position);
                } else {
                    let key = ProjectedItemKey {
                        turn_id,
                        item_id: item_key,
                    };
                    self.item_positions
                        .insert(key.clone(), self.item_order.len());
                    self.item_order.push(key);
                }
            }
        }
        if let Some(first_turn) = rebuild_from_turn {
            self.rebuild_item_suffix(first_turn);
        }
        Ok(())
    }

    fn ensure_turn(&mut self, turn_id: &str) {
        if self.turns.contains_key(turn_id) {
            return;
        }
        self.turn_positions
            .insert(turn_id.to_string(), self.turn_order.len());
        self.turn_order.push(turn_id.to_string());
        self.turns
            .insert(turn_id.to_string(), ProjectedTurn::default());
    }

    fn rebuild_item_suffix(&mut self, first_turn: usize) {
        // Preserve already indexed items of the first affected turn; its new
        // items follow them. All later positions are refreshed from turn order.
        let first_item = self
            .item_order
            .partition_point(|key| self.turn_positions[&key.turn_id] < first_turn);
        let prefix_len = self
            .item_order
            .partition_point(|key| self.turn_positions[&key.turn_id] <= first_turn);
        self.item_order.truncate(prefix_len);
        for (offset, turn_id) in self.turn_order[first_turn..].iter().enumerate() {
            let Some(turn) = self.turns.get(turn_id) else {
                continue;
            };
            let already_indexed = if offset == 0 { prefix_len - first_item } else { 0 };
            for item in turn.items.iter().skip(already_indexed) {
                let key = ProjectedItemKey {
                    turn_id: turn_id.clone(),
                    item_id: item.item.id().to_string(),
                };
                self.item_positions
                    .insert(key.clone(), self.item_order.len());
                self.item_order.push(key);
            }
        }
    }

    pub(super) fn append_pending(&mut self, items: Vec<RolloutItem>) {
        // Replay captures are persisted by the writer, but the history builder
        // ignores them. A lazy projection must not retain every full request
        // snapshot until its first pagination read.
        self.pending_items.extend(
            items
                .into_iter()
                .filter(|item| !matches!(item, RolloutItem::ContextReplay { .. })),
        );
    }

    fn commit_pending(&mut self) -> ThreadStoreResult<()> {
        if let Some(deferred) = &mut self.deferred {
            match deferred.append_committed(&self.pending_items) {
                Ok(()) => {
                    self.pending_items = Vec::new();
                    return Ok(());
                }
                Err(error) => {
                    // An auxiliary file must not make an otherwise successful
                    // writer barrier fail. Fall back to the existing eager view.
                    tracing::debug!(%error, "materializing deferred projection after spill failure");
                    let mut replacement = deferred.materialize()?;
                    replacement.apply_persisted_items(&self.pending_items)?;
                    *self = replacement;
                    return Ok(());
                }
            }
        }
        let pending_items = std::mem::take(&mut self.pending_items);
        self.apply_persisted_items(&pending_items)
    }

    fn list_turns(
        &self,
        params: &ListTurnsParams,
        anchor: Option<&TurnCursor>,
    ) -> ThreadStoreResult<TurnPage> {
        if self.source_partial {
            return Err(ThreadStoreError::Conflict {
                message: "rollout history has known reconstruction gaps; turn view is incomplete"
                    .into(),
            });
        }
        let anchor_index =
            anchor.and_then(|anchor| self.turn_positions.get(&anchor.turn_id).copied());
        if anchor.is_some() && anchor_index.is_none() {
            return Err(ThreadStoreError::InvalidRequest {
                message: "invalid cursor: anchor turn is no longer present".to_string(),
            });
        }

        let (start, end) = page_bounds(
            self.turn_order.len(),
            anchor_index,
            anchor.map(|anchor| anchor.include_anchor),
            params.sort_direction,
        );
        let has_more = end - start > params.page_size;
        let turns = ordered_page_indexes(start, end, params.sort_direction)
            .take(params.page_size)
            .map(|index| self.materialize_turn(&self.turn_order[index], params.items_view))
            .collect::<ThreadStoreResult<Vec<_>>>()?;
        let backwards_cursor = turns
            .first()
            .map(|turn| serialize_turn_cursor(turn.turn_id.as_str(), true))
            .transpose()?;
        let next_cursor = if has_more {
            turns
                .last()
                .map(|turn| serialize_turn_cursor(turn.turn_id.as_str(), false))
                .transpose()?
        } else {
            None
        };

        Ok(TurnPage {
            turns,
            next_cursor,
            backwards_cursor,
        })
    }

    fn list_items(
        &self,
        params: &ListItemsParams,
        anchor: Option<&ItemCursor>,
    ) -> ThreadStoreResult<ItemPage> {
        self.require_complete_item_view()?;
        let mut page_items = Vec::new();
        let has_more;
        if let Some(turn_id) = params.turn_id.as_deref() {
            let turn = self.item_turn(params.thread_id, turn_id)?;
            let anchor_index = anchor.and_then(|anchor| {
                (anchor.turn_id == turn_id)
                    .then(|| turn.item_indexes.get(&anchor.item_id).copied())
                    .flatten()
            });
            if anchor.is_some() && anchor_index.is_none() {
                return Err(ThreadStoreError::InvalidRequest {
                    message: "invalid cursor: anchor item is no longer present".to_string(),
                });
            }

            let (start, end) = page_bounds(
                turn.items.len(),
                anchor_index,
                anchor.map(|anchor| anchor.include_anchor),
                params.sort_direction,
            );
            has_more = end - start > params.page_size;
            page_items.reserve(params.page_size.min(end - start));
            for index in
                ordered_page_indexes(start, end, params.sort_direction).take(params.page_size)
            {
                page_items.push(self.materialize_item(turn_id, &turn.items[index])?);
            }
        } else {
            let anchor_index = anchor.and_then(|anchor| {
                self.item_positions
                    .get(&ProjectedItemKey {
                        turn_id: anchor.turn_id.clone(),
                        item_id: anchor.item_id.clone(),
                    })
                    .copied()
            });
            if anchor.is_some() && anchor_index.is_none() {
                return Err(ThreadStoreError::InvalidRequest {
                    message: "invalid cursor: anchor item is no longer present".to_string(),
                });
            }

            let (start, end) = page_bounds(
                self.item_order.len(),
                anchor_index,
                anchor.map(|anchor| anchor.include_anchor),
                params.sort_direction,
            );
            has_more = end - start > params.page_size;
            page_items.reserve(params.page_size.min(end - start));
            for index in
                ordered_page_indexes(start, end, params.sort_direction).take(params.page_size)
            {
                let key = &self.item_order[index];
                let item = self
                    .turns
                    .get(&key.turn_id)
                    .and_then(|turn| {
                        turn.item_indexes
                            .get(&key.item_id)
                            .and_then(|index| turn.items.get(*index))
                    })
                    .ok_or_else(|| {
                        projection_invariant_error("item order contains an unknown projected item")
                    })?;
                page_items.push(self.materialize_item(key.turn_id.as_str(), item)?);
            }
        }
        let backwards_cursor = page_items
            .first()
            .map(|item| serialize_item_cursor(item, true))
            .transpose()?;
        let next_cursor = if has_more {
            page_items
                .last()
                .map(|item| serialize_item_cursor(item, false))
                .transpose()?
        } else {
            None
        };

        Ok(ItemPage {
            items: page_items,
            next_cursor,
            backwards_cursor,
        })
    }

    fn require_complete_item_view(&self) -> ThreadStoreResult<()> {
        if self.source_partial {
            return Err(ThreadStoreError::Conflict {
                message: "rollout history has known reconstruction gaps; item view is incomplete"
                    .into(),
            });
        }
        Ok(())
    }

    fn item_turn(&self, thread_id: ThreadId, turn_id: &str) -> ThreadStoreResult<&ProjectedTurn> {
        self.turns
            .get(turn_id)
            .ok_or_else(|| ThreadStoreError::InvalidRequest {
                message: format!("turn {turn_id} is not present in thread {thread_id}"),
            })
    }

    fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
    ) -> ThreadStoreResult<Option<String>> {
        self.require_complete_item_view()?;
        let turn = self.item_turn(thread_id, turn_id)?;
        let Some(index) = turn.item_indexes.get(item_id) else {
            return Ok(None);
        };
        let item = turn.items.get(*index).ok_or_else(|| {
            projection_invariant_error("projected item index is out of bounds")
        })?;
        Ok(match &item.item {
            ThreadItem::CommandExecution {
                output_metadata: Some(metadata),
                ..
            } => metadata.raw_output_artifact_id.clone(),
            _ => None,
        })
    }

    fn materialize_item(
        &self,
        turn_id: &str,
        item: &ProjectedItem,
    ) -> ThreadStoreResult<StoredThreadItem> {
        Ok(StoredThreadItem {
            turn_id: Some(turn_id.to_string()),
            item_key: item.item.id().to_string(),
            item_ordinal: item.ordinal,
            item_created_at_ms: i64::try_from(item.ordinal).unwrap_or(i64::MAX),
            materialized_thread_item_json: Vec::new(),
            materialized_thread_item: Some(item.item.clone()),
        })
    }

    fn materialize_turn(
        &self,
        turn_id: &str,
        items_view: StoredTurnItemsView,
    ) -> ThreadStoreResult<StoredTurn> {
        let projected = self.turns.get(turn_id).ok_or_else(|| {
            projection_invariant_error("turn order contains an unknown projected turn")
        })?;
        let metadata = projected.metadata.as_ref();
        let (items, api_items_view) = match items_view {
            StoredTurnItemsView::NotLoaded => (Vec::new(), TurnItemsView::NotLoaded),
            StoredTurnItemsView::Summary => {
                (summary_items(&projected.items), TurnItemsView::Summary)
            }
            StoredTurnItemsView::Full => (
                projected
                    .items
                    .iter()
                    .map(|item| item.item.clone())
                    .collect(),
                TurnItemsView::Full,
            ),
        };
        let status = metadata
            .map(|metadata| metadata.status.clone())
            .unwrap_or(TurnStatus::InProgress);
        let turn = Turn {
            id: turn_id.to_string(),
            items,
            items_view: api_items_view,
            status: status.clone(),
            error: metadata.and_then(|metadata| metadata.error.clone()),
            started_at: metadata.and_then(|metadata| metadata.started_at),
            completed_at: metadata.and_then(|metadata| metadata.completed_at),
            duration_ms: metadata.and_then(|metadata| metadata.duration_ms),
            timing: if matches!(items_view, StoredTurnItemsView::Full) {
                metadata.and_then(|metadata| metadata.timing.clone())
            } else {
                None
            },
            surfaced_result: metadata.and_then(|metadata| metadata.surfaced_result.clone()),
        };

        Ok(StoredTurn {
            turn_id: turn_id.to_string(),
            items: Vec::new(),
            metadata_json: None,
            turn_created_at_ms: None,
            items_view,
            status: stored_turn_status(&status),
            error: turn.error.as_ref().map(|error| StoredTurnError {
                message: error.message.clone(),
                additional_details: error.additional_details.clone(),
            }),
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            duration_ms: turn.duration_ms,
            materialized_turn: Some(turn),
        })
    }
}

impl LocalThreadProjectionEntry {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(LocalThreadProjection::default())),
            operation_gate: Arc::new(Semaphore::new(1)),
            source_version: Mutex::new(None),
            payload_versions: Mutex::new(Vec::new()),
            gap_source_version: Mutex::new(None),
            gap_retry_after: Mutex::new(None),
            last_unloaded_read: StdMutex::new(None),
        }
    }

    fn last_unloaded_read(&self) -> Option<Instant> {
        *self
            .last_unloaded_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn mark_unloaded_read(&self) {
        *self
            .last_unloaded_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    pub(super) async fn acquire_operation(&self) -> ThreadStoreResult<OwnedSemaphorePermit> {
        Arc::clone(&self.operation_gate)
            .acquire_owned()
            .await
            .map_err(|_| ThreadStoreError::Internal {
                message: "local thread projection operation gate was closed".to_string(),
            })
    }

    async fn is_initialized(&self) -> bool {
        self.state.lock().await.initialized
    }

    async fn initialize(&self, items: Vec<RolloutItem>) -> ThreadStoreResult<()> {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        // Replaying a large rollout is CPU-bound. Retain the state guard in the
        // worker so cancellation cannot publish a half-built index or let a
        // following operation mutate it before reconstruction finishes.
        tokio::task::spawn_blocking(move || state.initialize(Cow::Owned(items)))
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection initialization failed: {error}"),
            })?
    }

    pub(super) async fn append_pending(&self, items: Vec<RolloutItem>) {
        self.state.lock().await.append_pending(items);
    }

    pub(super) async fn commit_pending(&self) -> ThreadStoreResult<()> {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        if state.pending_items.is_empty() {
            return Ok(());
        }
        tokio::task::spawn_blocking(move || state.commit_pending())
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection commit failed: {error}"),
            })?
    }

    async fn list_turns(
        &self,
        params: ListTurnsParams,
        anchor: Option<TurnCursor>,
        operation: OwnedSemaphorePermit,
    ) -> ThreadStoreResult<TurnPage> {
        let state = Arc::clone(&self.state).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            state.list_turns(&params, anchor.as_ref())
        })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection turn listing failed: {error}"),
            })?
    }

    async fn list_items(
        &self,
        params: ListItemsParams,
        anchor: Option<ItemCursor>,
        operation: OwnedSemaphorePermit,
    ) -> ThreadStoreResult<ItemPage> {
        let state = Arc::clone(&self.state).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            state.list_items(&params, anchor.as_ref())
        })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection item listing failed: {error}"),
            })?
    }
}

pub(super) async fn initialize_deferred(
    projection: &SharedLocalThreadProjection,
    home: PathBuf,
    history: Option<Arc<Vec<RolloutItem>>>,
) -> ThreadStoreResult<()> {
    let deferred = tokio::task::spawn_blocking(move || {
        let unspilled_seed = history.filter(|history| !history.is_empty()).map(|history| {
            let mut history = history;
            let keep = |item: &RolloutItem| !matches!(item, RolloutItem::ContextReplay { .. });
            if history.iter().all(keep) {
                history
            } else if let Some(items) = Arc::get_mut(&mut history) {
                items.retain(keep);
                history
            } else {
                Arc::new(history.iter().filter(|item| keep(item)).cloned().collect())
            }
        });
        let mut deferred = DeferredHistory { home, unspilled_seed, spill: None };
        if deferred.unspilled_seed.is_some() && let Err(error) = deferred.spill_seed() {
            // Startup remains available if the auxiliary log cannot be opened.
            tracing::debug!(%error, "retaining deferred seed after spill failure");
        }
        deferred
    })
    .await
    .map_err(|error| ThreadStoreError::Internal {
        message: format!("deferred thread projection initialization failed: {error}"),
    })?;
    let replacement = LocalThreadProjection {
        deferred: Some(deferred),
        ..Default::default()
    };
    let previous = {
        let mut source_version = projection.source_version.lock().await;
        let mut gap_source_version = projection.gap_source_version.lock().await;
        let mut state = projection.state.lock().await;

        // A new writer seed is not the snapshot authenticated by an earlier read.
        *source_version = None;
        *gap_source_version = None;
        std::mem::replace(&mut *state, replacement)
    };
    drop(previous);
    Ok(())
}

async fn initialize_from_store(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    rollout_path: Option<PathBuf>,
) -> ThreadStoreResult<(SharedLocalThreadProjection, OwnedSemaphorePermit, bool)> {
    // Declare cleanup before the state and operation locals, so cancellation
    // releases those pins before attempting an eviction pass.
    let mut cancelled_read = TrimUnloadedOnDrop(None);
    let projection = projection_entry(store, thread_id).await;
    cancelled_read.0 = TrimUnloadedOnDrop::new(store, &projection, true).0.take();
    let operation = projection.acquire_operation().await?;
    let has_live_recorder = store.live_recorders.lock().await.contains_key(&thread_id);
    if !has_live_recorder {
        // Bound idle cache growth before doing work that might fail or detach
        // on cancellation. Admission has pinned this operation's projection.
        evict_least_recent_unloaded_projections(store).await;
    }
    let rollout_path = if has_live_recorder {
        initialize_entry_from_store(store, thread_id, include_archived, &projection).await?;
        let can_revalidate = {
            let state = projection.state.lock().await;
            // A healthy writer projection is maintained incrementally. A degraded
            // resume seed can outlive a repaired payload, but only rebase after
            // the writer's barrier has settled its pending projection items.
            // An ordered append may already be on disk; including that tail here
            // could expose it early or replay it again at the next barrier.
            state.source_partial && state.pending_items.is_empty()
        };
        if !can_revalidate {
            cancelled_read.0 = None;
            return Ok((projection, operation, false));
        }
        Some(super::live_writer::rollout_path(store, thread_id).await?)
    } else {
        rollout_path
    };
    {
        // Compare the durable source (physical plain or compressed file).
        // An unloaded rollout may have changed externally; a known live gap may
        // have been repaired while the writer and its projection stayed loaded.
        let source_path = match rollout_path {
            Some(path) => codex_rollout::existing_rollout_path(&path).await,
            None => None,
        };
        let source_version = if let Some(path) = source_path {
            tokio::fs::metadata(&path)
                .await
                .ok()
                .map(|metadata| (path, metadata.len(), metadata.modified().ok()))
        } else {
            None
        };
        // The operation permit serializes initialization; the version lock need
        // not stay held while loading the durable history.
        let dependencies = projection.payload_versions.lock().await.clone();
        let source_changed = source_version.is_none()
            || *projection.source_version.lock().await != source_version
            || projection.gap_retry_after.lock().await.is_some_and(|deadline| Instant::now() >= deadline)
            || !codex_rollout::payload_versions_match(&dependencies).await;
        if source_changed {
            // An interrupted reload may finish in its blocking worker after the
            // caller drops the operation permit. Never associate that state with
            // the old source stamp, even if the source later returns to it.
            *projection.source_version.lock().await = None;
            // The canonical reader stamps each named dependency before hydration.
            // A repair/replacement during replay still invalidates the next page.
            let mut dependencies = None;
            let history = store
                .load_history_with_payload_versions(
                    LoadThreadHistoryParams {
                        thread_id,
                        include_archived,
                    },
                    Some(&mut dependencies),
                )
                .await?;
            if has_live_recorder && history.thread_id != thread_id {
                return Err(projection_invariant_error(
                    "live projection recovery loaded a different thread",
                ));
            }
            let degraded = history.items.iter().any(|item| match item {
                RolloutItem::ResponseItem(item) => {
                    codex_rollout::is_rollout_reconstruction_notice(item)
                }
                RolloutItem::Compacted(item) => {
                    item.replacement_history.as_ref().is_some_and(|items| {
                        items
                            .iter()
                            .any(codex_rollout::is_rollout_reconstruction_notice)
                    })
                }
                _ => false,
            });
            // Metadata stamps cannot prove content readability. Even confirmed
            // gaps must retry periodically after transient sharing/I/O failures.
            *projection.gap_retry_after.lock().await = degraded.then(||
                Instant::now() + std::time::Duration::from_secs(30));
            let confirmed_gap = {
                let mut gap_source_version = projection.gap_source_version.lock().await;
                let confirmed = degraded
                    && source_version.is_some()
                    && *gap_source_version == source_version;
                *gap_source_version = if degraded {
                    source_version.clone()
                } else {
                    None
                };
                confirmed
            };
            let cacheable = match &dependencies {
                Some(versions) if confirmed_gap => {
                    codex_rollout::payload_versions_match(versions).await
                }
                Some(versions) if !degraded => {
                    codex_rollout::payload_dependencies_unchanged(versions).await
                }
                _ => false,
            };
            // Keep the live conflict until canonical replay is complete and its
            // payloads stayed unchanged. Do not rebuild the same partial index.
            if !has_live_recorder || (!degraded && cacheable) {
                projection.initialize(history.items).await?;
            }
            *projection.payload_versions.lock().await = dependencies.unwrap_or_default();
            *projection.source_version.lock().await = if cacheable { source_version } else { None };
        }
    }
    if !has_live_recorder {
        projection.mark_unloaded_read();
        initialize_entry_from_store(store, thread_id, include_archived, &projection).await?;
    }
    cancelled_read.0 = None;
    Ok((projection, operation, !has_live_recorder))
}

struct TrimUnloadedOnDrop(Option<TrimUnloadedRead>);

struct TrimUnloadedRead {
    store: LocalThreadStore,
    pins: Option<(Arc<Semaphore>, Arc<Mutex<LocalThreadProjection>>)>,
}

impl TrimUnloadedOnDrop {
    fn new(store: &LocalThreadStore, projection: &SharedLocalThreadProjection, unloaded: bool) -> Self {
        Self(unloaded.then(|| TrimUnloadedRead {
            store: store.clone(),
            pins: Some((Arc::clone(&projection.operation_gate), Arc::clone(&projection.state))),
        }))
    }
}

impl Drop for TrimUnloadedOnDrop {
    fn drop(&mut self) {
        if let Some(TrimUnloadedRead { store, pins }) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Some((operation_gate, state)) = pins {
                    // A cancelled blocking worker can still own either pin.
                    let Ok(operation) = operation_gate.acquire().await else { return };
                    drop(state.lock().await);
                    drop(state);
                    drop(operation);
                }
                evict_least_recent_unloaded_projections(&store).await;
            });
        }
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Match recorder/projection admission and retirement order; only registry locks are nested"
)]
async fn evict_least_recent_unloaded_projections(store: &LocalThreadStore) {
    let evicted = {
        // Do not abandon the only post-cancellation sweep on transient writer
        // map contention. Take both maps in the common live -> projection order.
        let live_recorders = store.live_recorders.lock().await;
        let mut projections = store.projections.lock().await;
        let mut unloaded = projections
            .iter()
            .filter(|(thread_id, _)| !live_recorders.contains_key(thread_id))
            .map(|(thread_id, projection)| (projection.last_unloaded_read(), *thread_id))
            .collect::<Vec<_>>();
        if unloaded.len() <= MAX_UNLOADED_PROJECTIONS {
            return;
        }
        unloaded.sort_unstable_by_key(|(last_read, _)| std::cmp::Reverse(*last_read));
        let mut evicted = Vec::new();
        for (_, thread_id) in unloaded.into_iter().skip(MAX_UNLOADED_PROJECTIONS) {
            let idle = projections.get(&thread_id).is_some_and(|projection| {
                // The map is the only source of new holders. A detached blocking
                // worker may still own the state guard or permit after cancellation.
                Arc::strong_count(projection) == 1
                    && Arc::strong_count(&projection.state) == 1
                    && projection.operation_gate.available_permits() == 1
            });
            if idle && let Some(projection) = projections.remove(&thread_id) {
                evicted.push(projection);
            }
        }
        evicted
    };
    // A projection can hold a large history; destroy it after releasing both maps.
    drop(evicted);
}

async fn initialize_entry_from_store(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    projection: &SharedLocalThreadProjection,
) -> ThreadStoreResult<()> {
    if projection.is_initialized().await {
        return Ok(());
    }
    {
        let mut state = Arc::clone(&projection.state).lock_owned().await;
        if state.deferred.is_some() {
            return tokio::task::spawn_blocking(move || {
                let deferred = state.deferred.as_mut().ok_or_else(|| {
                    projection_invariant_error("deferred projection replay disappeared")
                })?;
                // Failure leaves the replay log and the unsettled queue intact.
                let mut replacement = deferred.materialize()?;
                replacement.pending_items = std::mem::take(&mut state.pending_items);
                *state = replacement;
                Ok(())
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("deferred thread projection initialization failed: {error}"),
            })?;
        }
    }
    let history = store
        .load_history(LoadThreadHistoryParams {
            thread_id,
            include_archived,
        })
        .await?;
    projection.initialize(history.items).await
}

// Pair lookup uses the same registry order as retirement. The recorder is
// checked again under publication order before an admitted operation can write.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Bind the projection to its recorder in live-recorders -> projections order"
)]
pub(super) async fn live_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<(RolloutRecorder, SharedLocalThreadProjection, OwnedSemaphorePermit)> {
    let (recorder, projection) = {
        let recorders = store.live_recorders.lock().await;
        let recorder = recorders
            .get(&thread_id)
            .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?
            .recorder
            .clone();
        let projection = existing_entry(store, thread_id).await.ok_or_else(||
            projection_invariant_error("live writer has no projection"))?;
        (recorder, projection)
    };
    let operation = projection.acquire_operation().await?;
    Ok((recorder, projection, operation))
}

pub(super) async fn existing_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> Option<SharedLocalThreadProjection> {
    store.projections.lock().await.get(&thread_id).cloned()
}

pub(super) async fn list_turns(
    store: &LocalThreadStore,
    params: ListTurnsParams,
) -> ThreadStoreResult<TurnPage> {
    require_positive_page_size(params.page_size)?;
    let anchor = params
        .cursor
        .as_deref()
        .map(parse_turn_cursor)
        .transpose()?;
    let rollout_path =
        validate_thread_visibility(store, params.thread_id, params.include_archived).await?;
    let (projection, operation, unloaded) = initialize_from_store(
        store,
        params.thread_id,
        params.include_archived,
        rollout_path,
    )
    .await?;
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let page = projection.list_turns(params, anchor, operation).await;
    release_read_projection(store, projection, cancelled_read).await;
    page
}

pub(super) async fn list_items(
    store: &LocalThreadStore,
    params: ListItemsParams,
) -> ThreadStoreResult<ItemPage> {
    require_positive_page_size(params.page_size)?;
    let anchor = params
        .cursor
        .as_deref()
        .map(parse_item_cursor)
        .transpose()?;
    let rollout_path =
        validate_thread_visibility(store, params.thread_id, params.include_archived).await?;
    let (projection, operation, unloaded) = initialize_from_store(
        store,
        params.thread_id,
        params.include_archived,
        rollout_path,
    )
    .await?;
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let page = projection.list_items(params, anchor, operation).await;
    release_read_projection(store, projection, cancelled_read).await;
    page
}

pub(super) async fn command_output_artifact_id(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    turn_id: &str,
    item_id: &str,
) -> ThreadStoreResult<Option<String>> {
    let rollout_path =
        validate_thread_visibility(store, thread_id, /*include_archived*/ true).await?;
    let (projection, operation, unloaded) =
        initialize_from_store(store, thread_id, /*include_archived*/ true, rollout_path).await?;
    // Check custody under the same operation and state pins as item pagination,
    // but clone only the requested artifact ID, not a page of command items.
    let cancelled_read = TrimUnloadedOnDrop::new(store, &projection, unloaded);
    let artifact_id = projection
        .state
        .lock()
        .await
        .command_output_artifact_id(thread_id, turn_id, item_id);
    drop(operation);
    release_read_projection(store, projection, cancelled_read).await;
    artifact_id
}

async fn release_read_projection(
    store: &LocalThreadStore,
    projection: SharedLocalThreadProjection,
    mut cancelled_read: TrimUnloadedOnDrop,
) {
    // Release projection pins but leave retry armed until the sweep settles.
    drop(projection);
    if let Some(trim) = cancelled_read.0.as_mut() {
        trim.pins = None;
        evict_least_recent_unloaded_projections(store).await;
        cancelled_read.0 = None;
    }
}

async fn validate_thread_visibility(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<Option<PathBuf>> {
    // Every projection read runs this check, so it resolves only the rollout path rather than a summary.
    super::read_thread::read_thread_rollout_path(store, thread_id, include_archived).await
}

pub(super) async fn projection_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> SharedLocalThreadProjection {
    store
        .projections
        .lock()
        .await
        .entry(thread_id)
        .or_insert_with(|| Arc::new(LocalThreadProjectionEntry::new()))
        .clone()
}

fn projection_invariant_error(message: &str) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("local thread projection invariant failed: {message}"),
    }
}

fn require_positive_page_size(page_size: usize) -> ThreadStoreResult<()> {
    if page_size == 0 {
        return Err(ThreadStoreError::InvalidRequest {
            message: "page size must be greater than zero".to_string(),
        });
    }
    Ok(())
}

fn page_bounds(
    len: usize,
    anchor_index: Option<usize>,
    include_anchor: Option<bool>,
    sort_direction: SortDirection,
) -> (usize, usize) {
    match (sort_direction, anchor_index, include_anchor) {
        (SortDirection::Asc, Some(anchor), Some(true)) => (anchor, len),
        (SortDirection::Asc, Some(anchor), _) => (anchor.saturating_add(1), len),
        (SortDirection::Asc, None, _) => (0, len),
        (SortDirection::Desc, Some(anchor), Some(true)) => (0, anchor.saturating_add(1)),
        (SortDirection::Desc, Some(anchor), _) => (0, anchor),
        (SortDirection::Desc, None, _) => (0, len),
    }
}

fn ordered_page_indexes(
    start: usize,
    end: usize,
    sort_direction: SortDirection,
) -> Box<dyn Iterator<Item = usize>> {
    match sort_direction {
        SortDirection::Asc => Box::new(start..end),
        SortDirection::Desc => Box::new((start..end).rev()),
    }
}

fn summary_items(items: &[ProjectedItem]) -> Vec<ThreadItem> {
    let first_user_message = items
        .iter()
        .map(|item| &item.item)
        .find(|item| matches!(item, ThreadItem::UserMessage { .. }))
        .cloned();
    let final_agent_message = items
        .iter()
        .rev()
        .map(|item| &item.item)
        .find(|item| matches!(item, ThreadItem::AgentMessage { interruption: None, .. }))
        .cloned();
    match (first_user_message, final_agent_message) {
        (Some(user_message), Some(agent_message)) if user_message.id() != agent_message.id() => {
            vec![user_message, agent_message]
        }
        (Some(user_message), _) => vec![user_message],
        (None, Some(agent_message)) => vec![agent_message],
        (None, None) => Vec::new(),
    }
}

fn stored_turn_status(status: &TurnStatus) -> StoredTurnStatus {
    match status {
        TurnStatus::Completed => StoredTurnStatus::Completed,
        TurnStatus::Interrupted => StoredTurnStatus::Interrupted,
        TurnStatus::Failed => StoredTurnStatus::Failed,
        TurnStatus::InProgress => StoredTurnStatus::InProgress,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnCursor {
    turn_id: String,
    include_anchor: bool,
}

fn parse_turn_cursor(cursor: &str) -> ThreadStoreResult<TurnCursor> {
    serde_json::from_str(cursor).map_err(|_| ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {cursor}"),
    })
}

fn serialize_turn_cursor(turn_id: &str, include_anchor: bool) -> ThreadStoreResult<String> {
    serde_json::to_string(&TurnCursor {
        turn_id: turn_id.to_string(),
        include_anchor,
    })
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to serialize turn cursor: {err}"),
    })
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemCursor {
    turn_id: String,
    item_id: String,
    include_anchor: bool,
}

fn parse_item_cursor(cursor: &str) -> ThreadStoreResult<ItemCursor> {
    serde_json::from_str(cursor).map_err(|_| ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {cursor}"),
    })
}

fn serialize_item_cursor(
    item: &StoredThreadItem,
    include_anchor: bool,
) -> ThreadStoreResult<String> {
    serde_json::to_string(&ItemCursor {
        turn_id: item.turn_id.clone().unwrap_or_default(),
        item_id: item.item_key.clone(),
        include_anchor,
    })
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to serialize item cursor: {err}"),
    })
}

