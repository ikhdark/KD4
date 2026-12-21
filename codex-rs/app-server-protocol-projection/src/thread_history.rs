use codex_app_server_protocol_types::SurfacedToolResult;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError as V2TurnError;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::TurnTiming;
use codex_protocol::items::TurnItem as CoreItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use std::collections::HashMap;
use tracing::warn;

mod changes;
mod items;
mod rollout;
mod shutdown;

use changes::ThreadHistoryChangeAccumulator;
pub use changes::ThreadHistoryChangeSet;
pub use changes::ThreadHistoryItemChange;
pub use changes::ThreadHistoryTurnChange;
use items::replace_turn_item;
pub use rollout::build_first_turns_page_from_rollout_items;
pub use rollout::build_turns_from_rollout_items;
pub use rollout::build_turns_from_rollout_items_with_items_view;
pub use rollout::build_turns_from_rollout_items_with_observer;

/// Select the opening user message and the last uninterrupted agent reply.
/// Callers hydrate, clone or move the selected items from their own source.
pub fn turn_summary_item_indices<T>(
    items: &[T],
    item: impl Fn(&T) -> &ThreadItem,
) -> (Option<usize>, Option<usize>) {
    let user = items.iter().position(|entry| matches!(item(entry), ThreadItem::UserMessage { .. }));
    let agent = items.iter()
        .rposition(|entry| matches!(item(entry), ThreadItem::AgentMessage { interruption: None, .. }))
        .filter(|&index| user.is_none_or(|user| item(&items[user]).id() != item(&items[index]).id()));
    (user, agent)
}

pub fn turn_abort_status(reason: &TurnAbortReason) -> TurnStatus {
    match reason {
        TurnAbortReason::InternalError | TurnAbortReason::ProcessLost => TurnStatus::Failed,
        _ => TurnStatus::Interrupted,
    }
}

fn has_visible_agent_message(item: &codex_protocol::items::AgentMessageItem) -> bool {
    item.interruption.is_some() || item.content.iter().any(|content| match content {
        codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
    })
}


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
    finished_item_indexes: Vec<HashMap<String, usize>>,
    current_turn: Option<PendingTurn>,
    rollback_eligible_turn_ids: std::collections::HashSet<String>,
    rolled_back_turn_ids: std::collections::HashSet<String>,
    retained_turn_override: Option<String>,
    current_rollout_index: usize,
    next_rollout_index: usize,
    active_change_set: Option<ThreadHistoryChangeAccumulator>,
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
            finished_item_indexes: Vec::new(),
            current_turn: None,
            rollback_eligible_turn_ids: std::collections::HashSet::new(),
            rolled_back_turn_ids: std::collections::HashSet::new(),
            retained_turn_override: None,
            current_rollout_index: 0,
            next_rollout_index: 0,
            active_change_set: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn is_rollback_eligible_turn(&self, turn_id: &str) -> bool {
        self.rollback_eligible_turn_ids.contains(turn_id)
    }

    /// Committed model input may have no completed user item, as with mailbox
    /// delivery. Live history supplies the owner from its event envelope.
    /// Eligibility never creates or reopens the owner in either history view.
    pub fn record_raw_user_turn_boundary(&mut self, turn_id: &str, item: &ResponseItem) -> bool {
        let eligible = match item {
            ResponseItem::AgentMessage { .. } => true,
            ResponseItem::Message { id: Some(id), role, .. } => {
                role == "user" && id.starts_with("msg_user_")
            }
            _ => false,
        };
        if eligible && !self.is_rollback_eligible_turn(turn_id) {
            let turn_index = if self.current_turn.as_ref().is_some_and(|turn| turn.id == turn_id) {
                Some(self.turns.len())
            } else {
                self.finished_turn_index(turn_id)
            };
            if let Some(turn_index) = turn_index {
                self.rollback_eligible_turn_ids.insert(turn_id.to_string());
                // A rebuilt live index receives rollback eligibility through
                // the returned change set, including for mail-only turns.
                self.record_changed_turn(turn_index);
            }
        }
        eligible
    }

    pub fn finish(mut self) -> Vec<Turn> {
        self.finish_current_turn();
        self.turns
    }

    pub fn active_turn_snapshot(&self) -> Option<Turn> {
        self.current_turn
            .as_ref()
            .map(Turn::from)
            .or_else(|| self.turns.last().cloned())
    }

    /// Lifecycle-only consumers need not clone the active turn's item payloads.
    pub fn active_turn_status(&self) -> Option<TurnStatus> {
        self.current_turn.as_ref().map(|turn| turn.status.clone())
            .or_else(|| self.turns.last().map(|turn| turn.status.clone()))
    }


    /// Returns the current turn id only while the turn is still in progress.
    pub fn in_progress_turn_id(&self) -> Option<&str> {
        self.current_turn
            .as_ref()
            .filter(|turn| turn.status == TurnStatus::InProgress)
            .map(|turn| turn.id.as_str())
    }

    /// Returns the active turn id without materializing a turn snapshot.
    pub fn active_turn_id(&self) -> Option<&str> {
        self.current_turn
            .as_ref()
            .map(|turn| turn.id.as_str())
            .or_else(|| self.turns.last().map(|turn| turn.id.as_str()))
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
            .filter(|turn| turn.opened_explicitly)
            .map(|turn| turn.id.clone())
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
                let closing = self.current_turn.as_ref()
                    .filter(|turn| turn.id == payload.turn_id)
                    .map(|_| self.turns.len());
                self.handle_turn_complete(payload);
                if let Some(index) = closing.or_else(|| self.finished_turn_index(&payload.turn_id)) {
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
        self.current_turn
            .as_ref()
            .is_some_and(|turn| turn.id == turn_id)
            || self.finished_turn_index(turn_id).is_some()
    }

    fn finished_turn_index(&self, turn_id: &str) -> Option<usize> {
        if self.retained_turn_override.as_deref() == Some(turn_id) {
            return Some(self.turns.len() - 1);
        }
        self.finished_turn_indexes.get(turn_id)?.first().copied()
    }

    fn finished_item_index(&self, turn_index: usize, item_id: &str) -> Option<usize> {
        if let Some(indexes) = self.finished_item_indexes.get(turn_index) {
            indexes.get(item_id).copied()
        } else {
            // Live history lends just one turn for the duration of this event.
            self.turns[turn_index].items.iter().position(|item| item.id() == item_id)
        }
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
            RolloutItem::ResponseItem(item) => {
                if let Some(turn_id) = item.turn_id() {
                    self.record_raw_user_turn_boundary(turn_id, item);
                }
            }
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

    fn handle_item_started(&mut self, payload: &ItemStartedEvent) {
        // User and streamed text/reasoning are materialized on completion. The
        // live stream owns their partial contents until then.
        if matches!(
            &payload.item,
            CoreItem::UserMessage(_) | CoreItem::AgentMessage(_) | CoreItem::Reasoning(_)
        ) {
            return;
        }
        self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item);
    }

    fn handle_item_completed(&mut self, payload: &ItemCompletedEvent) {
        // Legacy history may have a canonical user input without a start.
        // A raw message by itself is never proof of a visible submission.
        if let CoreItem::UserMessage(user) = &payload.item
            && user.id.starts_with("msg_user_")
            && !payload.turn_id.is_empty()
            && !self.contains_turn(&payload.turn_id)
            && !self.rolled_back_turn_ids.contains(&payload.turn_id)
            && self.current_turn.as_ref().is_none_or(|turn| turn.closed_by_abort || !turn.opened_explicitly)
        {
            self.finish_current_turn();
            self.current_turn = Some(self.new_turn(
                payload.turn_id.clone(), TurnStatus::InProgress, None, false,
            ));
            self.record_changed_turn(self.turns.len());
        }
        if let CoreItem::AgentMessage(agent) = &payload.item
            && !has_visible_agent_message(agent)
        {
            return;
        }
        self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item);
    }

    fn handle_materialized_item_lifecycle(&mut self, turn_id: &str, item: &CoreItem) {
        if matches!(item, CoreItem::UserMessage(_)) && self.contains_turn(turn_id) {
            self.rollback_eligible_turn_ids.insert(turn_id.to_string());
        }
        // Review finalization can run before the worker publishes TurnStarted.
        // The canonical exit carries its admitted owner even on that path.
        if matches!(item, CoreItem::ExitedReviewMode(_))
            && !turn_id.is_empty()
            && !self.contains_turn(turn_id)
            && !self.rolled_back_turn_ids.contains(turn_id)
            && self.current_turn.is_none()
        {
            self.current_turn = Some(self.new_turn(
                turn_id.to_string(),
                TurnStatus::InProgress,
                /*started_at*/ None,
                /*opened_explicitly*/ false,
            ));
            self.record_changed_turn(self.turns.len());
        }
        let item = self.materialize_item(item);
        self.upsert_item_in_turn_id(turn_id, item);
    }

    fn handle_error(&mut self, payload: &ErrorEvent) {
        if !payload.affects_turn_status() {
            return;
        }
        if let Some(turn) = self.current_turn.as_mut() {
            // An explicit abort already closed this turn; it stays current only
            // to collect late items. As after `turn_complete`, a later unscoped
            // error belongs to another request (for example, a rejected
            // follow-up turn start) and must not relabel the aborted outcome.
            if turn.closed_by_abort {
                return;
            }
            turn.status = TurnStatus::Failed;
            if !self.omit_page_payloads {
                turn.error = Some(V2TurnError {
                    message: payload.message.clone(),
                    codex_error_info: payload.codex_error_info.clone().map(Into::into),
                    additional_details: None,
                });
            }
            self.record_changed_turn(self.turns.len());
        }
    }

    fn handle_turn_aborted(&mut self, payload: &TurnAbortedEvent) {
        let abort_status = turn_abort_status(&payload.reason);
        let omit_page_payloads = self.omit_page_payloads;
        let apply_abort = |turn: &mut PendingTurn| {
            turn.status = abort_status.clone();
            if abort_status != TurnStatus::Failed {
                turn.error = None;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            turn.timing = (!omit_page_payloads)
                .then(|| payload.timing.as_deref().cloned())
                .flatten();
            turn.surfaced_result = None;
            turn.closed_by_abort = true;
        };
        // Older rollouts omitted the owner. Only the open occurrence may
        // inherit an unscoped abort; never fall back from an explicit ID.
        let index = if let Some(turn) = self.current_turn.as_mut().filter(|turn| {
            payload.turn_id.as_ref().map_or(!turn.closed_by_abort, |id| id == &turn.id)
        }) {
            apply_abort(turn);
            self.turns.len()
        } else if let Some(turn_index) = payload.turn_id.as_deref().and_then(|id| self.finished_turn_index(id)) {
            let turn = &mut self.turns[turn_index];
            turn.status = abort_status;
            if turn.status != TurnStatus::Failed {
                turn.error = None;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            turn.timing = (!omit_page_payloads)
                .then(|| payload.timing.as_deref().cloned())
                .flatten();
            turn.surfaced_result = None;
            turn_index
        } else {
            return;
        };
        self.record_changed_turn(index);
        // A process loss can bypass the core paired-lifecycle close. Mirror
        // its unreported wait outcome without inventing child statuses.
        let items = if index == self.turns.len() {
            &mut self.current_turn.as_mut().expect("active abort owner").items
        } else {
            &mut self.turns[index].items
        };
        for (position, item) in items.iter_mut().enumerate() {
            if let ThreadItem::CollabAgentToolCall {
                tool: codex_app_server_protocol_types::CollabAgentTool::Wait,
                status,
                ..
            } = item
                && *status == codex_app_server_protocol_types::CollabAgentToolCallStatus::InProgress
            {
                *status = codex_app_server_protocol_types::CollabAgentToolCallStatus::Failed;
                if let Some(changes) = self.active_change_set.as_mut() {
                    changes.changed_items.insert((index, position));
                }
            }
        }
    }

    fn handle_turn_started(&mut self, payload: &TurnStartedEvent) {
        self.finish_current_turn();
        let turn = self.new_turn(
            payload.turn_id.clone(),
            TurnStatus::InProgress,
            payload.started_at,
            /*opened_explicitly*/ true,
        );
        self.record_changed_turn(self.turns.len());
        self.current_turn = Some(turn);
    }

    fn handle_turn_complete(&mut self, payload: &TurnCompleteEvent) {
        let omit_page_payloads = self.omit_page_payloads;
        let terminal_error = payload.error.as_ref().filter(|_| !omit_page_payloads).map(|error| V2TurnError {
            message: error.message.clone(),
            codex_error_info: error.codex_error_info.clone().map(Into::into),
            additional_details: None,
        });
        let apply_completion = |turn: &mut PendingTurn| {
            if payload.error.is_some() {
                turn.status = TurnStatus::Failed;
                turn.error = terminal_error.clone();
            } else if matches!(turn.status, TurnStatus::Completed | TurnStatus::InProgress) {
                turn.status = TurnStatus::Completed;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            turn.timing = (!omit_page_payloads)
                .then(|| payload.timing.as_deref().cloned())
                .flatten();
            turn.surfaced_result = (!omit_page_payloads).then(|| payload.surfaced_result.clone()).flatten();
        };

        // Prefer an exact ID match from the active turn and then close it.
        if let Some(current_turn) = self
            .current_turn
            .as_mut()
            .filter(|turn| turn.id == payload.turn_id)
        {
            apply_completion(current_turn);
            self.record_changed_turn(self.turns.len());
            self.finish_current_turn();
            return;
        }

        if let Some(turn_index) = self.finished_turn_index(&payload.turn_id) {
            let turn = &mut self.turns[turn_index];
            if payload.error.is_some() {
                turn.status = TurnStatus::Failed;
                turn.error = terminal_error.clone();
            } else if matches!(turn.status, TurnStatus::Completed | TurnStatus::InProgress) {
                turn.status = TurnStatus::Completed;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            turn.timing = (!omit_page_payloads)
                .then(|| payload.timing.as_deref().cloned())
                .flatten();
            turn.surfaced_result = (!omit_page_payloads).then(|| payload.surfaced_result.clone()).flatten();
            self.record_changed_turn(turn_index);
        }
    }

    fn handle_thread_rollback(&mut self, payload: &ThreadRolledBackEvent) {
        self.finish_current_turn();

        let n = usize::try_from(payload.num_turns).unwrap_or(usize::MAX);
        let mut remaining = n;
        let mut retained_len = self.turns.len();
        while retained_len > 0 && remaining > 0 {
            retained_len -= 1;
            if self.is_rollback_eligible_turn(&self.turns[retained_len].id) {
                remaining -= 1;
            }
        }
        if let Some(changes) = self.active_change_set.as_mut() {
            changes.removed_turn_ids.extend(
                self.turns[retained_len..]
                    .iter()
                    .map(|turn| turn.id.clone()),
            );
            changes
                .changed_items
                .retain(|(turn_index, _)| *turn_index < retained_len);
            changes
                .changed_turns
                .retain(|turn_index| *turn_index < retained_len);
        }

        for turn in &self.turns[retained_len..] {
            self.rollback_eligible_turn_ids.remove(&turn.id);
            self.rolled_back_turn_ids.insert(turn.id.clone());
        }
        for position in (retained_len..self.turns.len()).rev() {
            let turn = &self.turns[position];
            if let Some(positions) = self.finished_turn_indexes.get_mut(&turn.id) {
                let removed = positions.pop();
                debug_assert_eq!(removed, Some(position));
                if positions.is_empty() {
                    self.finished_turn_indexes.remove(&turn.id);
                }
            }
        }
        self.finished_item_indexes.truncate(retained_len);
        self.shutdown.rollback(retained_len);
        self.turns.truncate(retained_len);
        if let Some(sources) = self.page_sources.as_mut() {
            sources.truncate(retained_len);
        }
    }

    fn finish_current_turn(&mut self) {
        if let Some(mut turn) = self.current_turn.take() {
            let position = self.turns.len();
            self.finished_turn_indexes.entry(turn.id.clone()).or_default().push(position);
            self.finished_item_indexes.push(std::mem::take(&mut turn.item_indexes));
            self.turns.push(Turn::from(turn));
        }
    }

    fn new_turn(
        &self,
        id: String,
        status: TurnStatus,
        started_at: Option<i64>,
        opened_explicitly: bool,
    ) -> PendingTurn {
        PendingTurn {
            id,
            items: Vec::new(),
            item_indexes: HashMap::new(),
            error: None,
            status,
            started_at,
            completed_at: None,
            duration_ms: None,
            timing: None,
            surfaced_result: None,
            opened_explicitly,
            closed_by_abort: false,
            rollout_start_index: self.current_rollout_index,
        }
    }

    fn upsert_item_in_turn_id(&mut self, turn_id: &str, item: ThreadItem) {
        if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
            let index = turn.upsert_item(item);
            self.record_changed_item(self.turns.len(), index);
        } else if let Some(turn_index) = self.finished_turn_index(turn_id) {
            let index = self.finished_item_index(turn_index, item.id())
                .unwrap_or(self.turns[turn_index].items.len());
            self.store_item_at(ItemLocation { turn: turn_index, item: index }, item);
        } else {
            warn!(
                item_id = item.id(),
                "dropping turn-scoped item for unknown turn id `{turn_id}`"
            );
        }
    }

    fn item_at(&self, location: ItemLocation) -> &ThreadItem {
        if location.turn == self.turns.len() {
            &self.current_turn.as_ref().unwrap_or_else(|| unreachable!("active item owner")).items[location.item]
        } else {
            &self.turns[location.turn].items[location.item]
        }
    }

    fn store_item_at(&mut self, location: ItemLocation, item: ThreadItem) {
        let ItemLocation { turn, item: index } = location;
        let items = &mut self.turns[turn].items;
        if let Some(previous) = items.get_mut(index) {
            replace_turn_item(previous, item);
        } else {
            if let Some(indexes) = self.finished_item_indexes.get_mut(turn) {
                indexes.insert(item.id().to_string(), index);
            }
            items.push(item);
        }
        self.record_changed_item(turn, index);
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
    id: String,
    items: Vec<ThreadItem>,
    item_indexes: HashMap<String, usize>,
    error: Option<TurnError>,
    status: TurnStatus,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    timing: Option<TurnTiming>,
    surfaced_result: Option<SurfacedToolResult>,
    /// Whether the worker published its start before the review owner finalized.
    opened_explicitly: bool,
    /// True once a `turn_aborted` event closed this turn. It may stay current
    /// to collect late items, but later unscoped errors belong to other requests.
    closed_by_abort: bool,
    /// Index of the rollout item that opened this turn during replay.
    rollout_start_index: usize,
}

impl PendingTurn {
    fn upsert_item(&mut self, item: ThreadItem) -> usize {
        if let Some(&index) = self.item_indexes.get(item.id()) {
            replace_turn_item(&mut self.items[index], item);
            index
        } else {
            let index = self.items.len();
            self.item_indexes.insert(item.id().to_string(), index);
            self.items.push(item);
            index
        }
    }
}

impl From<PendingTurn> for Turn {
    fn from(value: PendingTurn) -> Self {
        Self {
            id: value.id,
            items: value.items,
            items_view: TurnItemsView::Full,
            error: value.error,
            status: value.status,
            started_at: value.started_at,
            completed_at: value.completed_at,
            duration_ms: value.duration_ms,
            timing: value.timing,
            surfaced_result: value.surfaced_result,
        }
    }
}

impl From<&PendingTurn> for Turn {
    fn from(value: &PendingTurn) -> Self {
        Self {
            id: value.id.clone(),
            items: value.items.clone(),
            items_view: TurnItemsView::Full,
            error: value.error.clone(),
            status: value.status.clone(),
            started_at: value.started_at,
            completed_at: value.completed_at,
            duration_ms: value.duration_ms,
            timing: value.timing.clone(),
            surfaced_result: value.surfaced_result.clone(),
        }
    }
}
