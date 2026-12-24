mod pagination;
mod read_cache;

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

use codex_app_server_protocol::ThreadHistoryBuilder;
use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_app_server_protocol::ThreadHistoryTurnChange;
use codex_app_server_protocol::ThreadItem;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutRecorder;
use codex_rollout::is_persisted_rollout_item;
use codex_rollout::persisted_rollout_items;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) use pagination::command_output_artifact_id;
pub(super) use pagination::list_items;
pub(super) use pagination::list_turns;

pub(super) type SharedLocalThreadProjection = Arc<LocalThreadProjectionEntry>;

pub(super) struct LocalThreadProjectionEntry {
    state: Arc<Mutex<LocalThreadProjection>>,
    operation_gate: Arc<Semaphore>,
    source_version: Mutex<Option<codex_rollout::RolloutHistoryVersion>>,
    payload_versions: Mutex<Vec<codex_rollout::PayloadDependencyVersion>>,
    /// Source version whose last unloaded read had reconstruction gaps.
    gap_source_version: Mutex<Option<codex_rollout::RolloutHistoryVersion>>,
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
        let spill = self.spill.as_mut().ok_or_else(|| io::Error::other("missing replay log"))?;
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
        let mut replacement = Self {
            source_partial: codex_rollout::ensure_rollout_source_integrity(&items).is_err(),
            ..Default::default()
        };
        let persisted_items = match items {
            Cow::Owned(mut items) => {
                items.retain(is_persisted_rollout_item);
                Cow::Owned(items)
            }
            Cow::Borrowed(items) if items.iter().all(is_persisted_rollout_item) => {
                Cow::Borrowed(items)
            }
            Cow::Borrowed(items) => Cow::Owned(persisted_rollout_items(items)),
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
        // Never publish a merged index, but do not fail the writer barrier
        // because this history cannot be represented by an ID-keyed view.
        if self.builder.ensure_unambiguous_turn_ids().is_err() {
            return Ok(());
        }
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

    pub(super) async fn mark_incomplete(&self) {
        self.state.lock().await.source_partial = true;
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
        // Acquire the independent slots before publishing any of the replacement.
        let (mut source_version, mut gap_source_version, mut state) = tokio::join!(
            projection.source_version.lock(),
            projection.gap_source_version.lock(),
            projection.state.lock(),
        );

        // A new writer seed is not the snapshot authenticated by an earlier read.
        *source_version = None;
        *gap_source_version = None;
        std::mem::replace(&mut *state, replacement)
    };
    drop(previous);
    Ok(())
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
