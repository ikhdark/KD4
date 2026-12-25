//! The history reducer: builder state, event dispatch, turn lookup, active-turn queries and change recording.

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use std::collections::HashMap;

mod changes;
mod item_placement;
mod items;
mod rollback;
mod rollout;
mod shutdown;
mod turn_lifecycle;
mod turn_summary;

use changes::ThreadHistoryChangeAccumulator;
pub use changes::ThreadHistoryChangeSet;
pub use changes::ThreadHistoryItemChange;
pub use changes::ThreadHistoryTurnChange;
pub use rollout::build_first_turns_page_from_rollout_items;
pub use rollout::build_turns_from_rollout_items;
pub use rollout::build_turns_from_rollout_items_with_items_view;
pub use rollout::build_turns_from_rollout_items_with_observer;
pub use rollback::ImplicitRollbackBoundaries;
pub use turn_lifecycle::turn_abort_status;
pub use turn_lifecycle::turn_error_from_event;
pub use turn_lifecycle::turn_start_acknowledgment;
pub use turn_summary::turn_summary_item_indices;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ItemLocation {
    turn: usize,
    item: usize,
}

pub struct ThreadHistoryBuilder {
    omit_tool_payloads: bool,
    // Page replays also elide otherwise unreturned turn metadata and tool state.
    omit_page_payloads: bool,
    page_sources: Option<Vec<Vec<usize>>>,
    capture_summary_sources: bool,
    summary_source_location: Option<ItemLocation>,
    turns: Vec<Turn>,
    shutdown: shutdown::CommandShutdowns,
    // Keep the earliest retained owner when a rollout reuses a turn ID.
    finished_turn_indexes: HashMap<String, Vec<usize>>,
    ambiguous_turn_ids: bool,
    finished_item_indexes: Vec<HashMap<String, usize>>,
    current_turn: Option<PendingTurn>,
    rollback_eligible_turn_ids: std::collections::HashSet<String>,
    implicit_raw_boundaries: ImplicitRollbackBoundaries,
    retained_turn_override: Option<String>,
    current_rollout_index: usize,
    next_rollout_index: usize,
    active_change_set: Option<ThreadHistoryChangeAccumulator>,
}

pub fn ambiguous_turn_id_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "rollout contains repeated turn IDs; history cannot be indexed unambiguously",
    )
}

impl Default for ThreadHistoryBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadHistoryBuilder {
    pub fn new() -> Self {
        Self {
            omit_tool_payloads: false,
            omit_page_payloads: false,
            page_sources: None,
            capture_summary_sources: false,
            summary_source_location: None,
            turns: Vec::new(),
            shutdown: shutdown::CommandShutdowns::default(),
            finished_turn_indexes: HashMap::new(),
            ambiguous_turn_ids: false,
            finished_item_indexes: Vec::new(),
            current_turn: None,
            rollback_eligible_turn_ids: std::collections::HashSet::new(),
            implicit_raw_boundaries: ImplicitRollbackBoundaries::default(),
            retained_turn_override: None,
            current_rollout_index: 0,
            next_rollout_index: 0,
            active_change_set: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// An external index owns the pairing window and rollback tombstones
    /// across terminal events. Borrow them only for this reduction.
    pub fn handle_indexed_event_with_changes(
        &mut self,
        event: &EventMsg,
        retained: Option<&mut Turn>,
        boundaries: &mut ImplicitRollbackBoundaries,
    ) -> ThreadHistoryChangeSet {
        self.implicit_raw_boundaries = std::mem::take(boundaries);
        let changes = match retained {
            Some(turn) => self.handle_event_with_retained_turn(event, turn),
            None => self.handle_event_with_changes(event),
        };
        *boundaries = std::mem::take(&mut self.implicit_raw_boundaries);
        changes
    }

    pub fn finish(mut self) -> Vec<Turn> {
        self.finish_current_turn();
        self.turns
    }

    fn active_turn(&self) -> Option<&Turn> {
        self.current_turn.as_ref().map(|pending| &pending.turn)
            .or_else(|| self.turns.last())
    }

    pub fn active_turn_snapshot(&self) -> Option<Turn> {
        self.active_turn().cloned()
    }

    /// Lifecycle-only consumers need not clone the active turn's item payloads.
    pub fn active_turn_status(&self) -> Option<TurnStatus> {
        self.active_turn().map(|turn| turn.status.clone())
    }


    /// Returns the current turn id only while the turn is still in progress.
    pub fn in_progress_turn_id(&self) -> Option<&str> {
        self.current_turn
            .as_ref()
            .filter(|pending| pending.turn.status == TurnStatus::InProgress)
            .map(|pending| pending.turn.id.as_str())
    }

    /// Returns the active turn id without materializing a turn snapshot.
    pub fn active_turn_id(&self) -> Option<&str> {
        self.active_turn().map(|turn| turn.id.as_str())
    }

    /// Returns the index of the active turn snapshot within the finished turn list.
    ///
    /// When a turn is still open, this is the index it will occupy after
    /// `finish`. When no turn is open, it is the index of the last finished turn.
    pub fn active_turn_position(&self) -> Option<usize> {
        if self.current_turn.is_some() {
            Some(self.turns.len())
        } else if self.turns.is_empty() {
            None
        } else {
            Some(self.turns.len() - 1)
        }
    }

    pub fn has_active_turn(&self) -> bool {
        self.current_turn.is_some()
    }

    /// An error may set Failed before the terminal record has been appended.
    pub fn active_turn_was_aborted(&self) -> bool {
        self.current_turn.as_ref().is_some_and(|turn| turn.closed_by_abort)
    }

    pub fn active_turn_id_if_explicit(&self) -> Option<String> {
        self.current_turn
            .as_ref()
            .filter(|pending| pending.opened_explicitly)
            .map(|pending| pending.turn.id.clone())
    }

    pub fn active_turn_start_index(&self) -> Option<usize> {
        self.current_turn
            .as_ref()
            .map(|turn| turn.rollout_start_index)
    }

    /// Shared reducer for persisted history and live replay.
    pub fn handle_event(&mut self, event: &EventMsg) {
        self.handle_recorded_event(event);
    }

    fn handle_recorded_event(&mut self, event: &EventMsg) {
        match event {
            EventMsg::ItemStarted(payload) => self.handle_item_started(payload),
            EventMsg::ItemCompleted(payload) => self.handle_item_completed(payload),
            EventMsg::Error(payload) => self.handle_error(payload),
            EventMsg::ThreadRolledBack(payload) => self.handle_thread_rollback(payload),
            EventMsg::TurnAborted(payload) => self.handle_turn_aborted(payload),
            EventMsg::TurnStarted(payload) => self.handle_turn_started(payload),
            EventMsg::TurnComplete(payload) => self.handle_turn_complete(payload),
            EventMsg::ImportedTurnClosed(payload) => {
                if let Some(index) = self.close_turn(&payload.turn_id) {
                    // The stable wire status stays `completed`; completion facts
                    // the imported source never asserted remain absent.
                    let turn = &mut self.turns[index];
                    turn.status = TurnStatus::Completed;
                    turn.error = None;
                    turn.completed_at = None;
                    turn.duration_ms = None;
                    turn.timing = None;
                    turn.surfaced_result = None;
                    self.record_changed_turn(index);
                }
            }
            _ => {}
        }
    }

    /// Handles one live event and returns its incremental history projection.
    pub fn handle_event_with_changes(&mut self, event: &EventMsg) -> ThreadHistoryChangeSet {
        self.collect_changes(|builder| builder.handle_event(event))
    }

    /// Explicit turn ownership carried by item and terminal lifecycle events.
    pub fn scoped_event_turn_id(event: &EventMsg) -> Option<&str> {
        match event {
            EventMsg::ItemStarted(value) => Some(value.turn_id.as_str()),
            EventMsg::ItemCompleted(value) => Some(value.turn_id.as_str()),
            EventMsg::TurnComplete(value) | EventMsg::ImportedTurnClosed(value) => {
                Some(value.turn_id.as_str())
            }
            EventMsg::TurnAborted(value) => value.turn_id.as_deref(),
            _ => None,
        }
        .filter(|id| !id.is_empty())
    }

    pub fn contains_turn(&self, turn_id: &str) -> bool {
        self.turn_index(turn_id).is_some()
    }

    fn turn_index(&self, turn_id: &str) -> Option<usize> {
        if self.current_turn.as_ref().is_some_and(|pending| pending.turn.id == turn_id) {
            Some(self.turns.len())
        } else {
            self.finished_turn_index(turn_id)
        }
    }

    fn finished_turn_index(&self, turn_id: &str) -> Option<usize> {
        if self.retained_turn_override.as_deref() == Some(turn_id) {
            return Some(self.turns.len() - 1);
        }
        self.finished_turn_indexes.get(turn_id)?.first().copied()
    }

    /// Reduce a late scoped event against a turn retained by an external index.
    /// Moves its item buffer temporarily, rather than retaining or cloning a
    /// second copy of the index's completed history. The current turn remains
    /// owned by this reducer.
    pub fn handle_event_with_retained_turn(
        &mut self,
        event: &EventMsg,
        turn: &mut Turn,
    ) -> ThreadHistoryChangeSet {
        assert_eq!(Self::scoped_event_turn_id(event), Some(turn.id.as_str()));
        assert!(!self.contains_turn(&turn.id));
        let items = std::mem::take(&mut turn.items);
        let mut retained = turn.clone();
        retained.items = items;
        let position = self.turns.len();
        self.turns.push(retained);
        self.retained_turn_override = Some(turn.id.clone());
        let changes = self.handle_event_with_changes(event);
        self.retained_turn_override = None;
        *turn = self.turns.remove(position);
        changes
    }

    pub fn handle_rollout_item(&mut self, item: &RolloutItem) {
        self.current_rollout_index = self.next_rollout_index;
        self.next_rollout_index += 1;
        match item {
            RolloutItem::EventMsg(event) => self.handle_recorded_event(event),
            RolloutItem::ResponseItem(item) => self.record_rollout_instruction(item),
            // Core consumes the compaction checkpoint and other non-item
            // records. This view renders the owned ContextCompaction item.
            RolloutItem::Compacted(_)
            | RolloutItem::InterAgentCommunicationMetadata { .. }
            | RolloutItem::ToolManifest(_)
            | RolloutItem::ContextReplay { .. }
            | RolloutItem::SamplingBoundary(_)
            | RolloutItem::ReasoningGeneration(_)
            | RolloutItem::TurnContext(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::AdditionalContextState { .. }
            | RolloutItem::SessionMeta(_) => {}
            RolloutItem::SessionDiagnostics(diagnostics) => {
                for row in &diagnostics.observations {
                    self.observe_command_shutdown(row);
                }
            }
        }
    }

    /// Handles a rollout item and returns the materialized items or turn metadata
    /// changed by that one append.
    pub fn handle_rollout_item_with_changes(
        &mut self,
        item: &RolloutItem,
    ) -> ThreadHistoryChangeSet {
        self.collect_changes(|builder| builder.handle_rollout_item(item))
    }

    /// Handles rollout items in order and returns a coalesced end-of-batch
    /// change set. Multiple changes to the same item or turn are deduplicated
    /// so only the latest snapshot is emitted.
    pub fn handle_rollout_items_with_changes(
        &mut self,
        items: &[RolloutItem],
    ) -> ThreadHistoryChangeSet {
        self.collect_changes(|builder| {
            for item in items {
                builder.handle_rollout_item(item);
            }
        })
    }

    fn collect_changes(&mut self, handle: impl FnOnce(&mut Self)) -> ThreadHistoryChangeSet {
        debug_assert!(self.active_change_set.is_none());
        self.active_change_set = Some(ThreadHistoryChangeAccumulator::default());
        handle(self);
        self.active_change_set
            .take()
            .unwrap_or_default()
            .finish(self)
    }

    /// ID-keyed indexes cannot distinguish two simultaneously retained turns.
    /// A later rollback cannot repair an already merged incremental index.
    pub fn ensure_unambiguous_turn_ids(&self) -> std::io::Result<()> {
        if self.ambiguous_turn_ids {
            return Err(ambiguous_turn_id_error());
        }
        Ok(())
    }

    fn turn_at(&self, index: usize) -> &Turn {
        if index == self.turns.len() {
            &self.current_turn.as_ref().unwrap_or_else(|| unreachable!("active turn owner")).turn
        } else {
            &self.turns[index]
        }
    }

        fn record_page_source(&mut self, turn_index: usize) {
        if let Some(sources) = self.page_sources.as_mut() {
            if turn_index >= sources.len() {
                sources.resize_with(turn_index + 1, Vec::new);
            }
            let owned = &mut sources[turn_index];
            if owned.last() != Some(&self.current_rollout_index) {
                owned.push(self.current_rollout_index);
            }
        }
    }

    fn record_changed_item(&mut self, turn_index: usize, item_index: usize) {
        self.index_command_shutdown(ItemLocation { turn: turn_index, item: item_index });
        self.record_page_source(turn_index);
        if self.capture_summary_sources {
            let location = ItemLocation { turn: turn_index, item: item_index };
            if matches!(self.item_at(location), ThreadItem::UserMessage { .. } | ThreadItem::AgentMessage { .. }) {
                self.summary_source_location = Some(location);
            }
        }
        if let Some(changes) = self.active_change_set.as_mut() {
            changes.changed_items.insert((turn_index, item_index));
        }
    }

    fn record_changed_turn(&mut self, turn_index: usize) {
        self.record_page_source(turn_index);
        if let Some(changes) = self.active_change_set.as_mut() {
            changes.changed_turns.insert(turn_index);
        }
    }
}

struct PendingTurn {
    turn: Turn,
    item_indexes: HashMap<String, usize>,
    /// Whether the worker published its start before the review owner finalized.
    opened_explicitly: bool,
    /// True once a `turn_aborted` event closed this turn. It may stay current
    /// to collect late items, but later unscoped errors belong to other requests.
    closed_by_abort: bool,
    /// Index of the rollout item that opened this turn during replay.
    rollout_start_index: usize,
}
