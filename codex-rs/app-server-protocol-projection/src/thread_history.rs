use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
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
use std::collections::BTreeMap;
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
    // Deferred input (even a prior suspended start) precedes the current
    // submission. Prefer the last verified start, then the first unmarked
    // user, then the first steer in a turn containing only steers.
    let mut start = None;
    let mut legacy = None;
    let mut steer = None;
    for (index, entry) in items.iter().enumerate() {
        if let ThreadItem::UserMessage { is_turn_start, .. } = item(entry) {
            match is_turn_start {
                Some(true) => start = Some(index),
                None => legacy = legacy.or(Some(index)),
                Some(false) => steer = steer.or(Some(index)),
            }
        }
    }
    let user = start.or(legacy).or(steer);
    let agent = items.iter()
        .rposition(|entry| matches!(item(entry), ThreadItem::AgentMessage { interruption: None, .. }))
        .filter(|&index| user.is_none_or(|user| item(&items[user]).id() != item(&items[index]).id()));
    (user, agent)
}

pub fn turn_abort_status(reason: &TurnAbortReason) -> TurnStatus {
    match reason {
        TurnAbortReason::InternalError | TurnAbortReason::ProcessLost => TurnStatus::Failed,
        TurnAbortReason::Interrupted
        | TurnAbortReason::Replaced
        | TurnAbortReason::ReviewEnded
        | TurnAbortReason::BudgetLimited
        | TurnAbortReason::SessionShutdown => TurnStatus::Interrupted,
    }
}

/// Acknowledges an accepted start without claiming observed timestamps or loaded items.
pub fn turn_start_acknowledgment(turn_id: String) -> Turn {
    Turn {
        id: turn_id,
        items: Vec::new(),
        items_view: TurnItemsView::NotLoaded,
        error: None,
        status: TurnStatus::InProgress,
        started_at: None,
        completed_at: None,
        duration_ms: None,
        timing: None,
        surfaced_result: None,
    }
}

pub fn turn_error_from_event(payload: ErrorEvent) -> TurnError {
    TurnError {
        message: payload.message,
        codex_error_info: payload.codex_error_info.map(Into::into),
        additional_details: None,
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

#[derive(Clone)]
enum ImplicitInput {
    Raw(usize),
    Completed,
}

#[derive(Clone)]
struct RawBoundary {
    visible: usize,
    owner: Option<String>,
    input_id: Option<String>,
}

/// Keep rollback provenance, not raw content, across listener resets. The
/// completed item and the raw input can straddle a prepared index install.
#[derive(Clone, Default)]
pub struct ImplicitRollbackBoundaries {
    raw: BTreeMap<usize, RawBoundary>,
    inputs: HashMap<String, ImplicitInput>,
    // Only implicit turns depend on the completion that opened them. Keep
    // that identity even after the raw partner consumed the pending pair.
    opening_inputs: HashMap<String, String>,
    removed_owners: std::collections::HashSet<String>,
    removed_inputs: std::collections::HashSet<String>,
}

impl ImplicitRollbackBoundaries {
    pub fn record_raw(&mut self, visible: usize, owner: &str, item: &ResponseItem) {
        if !ThreadHistoryBuilder::is_raw_instruction(item) || self.removed_owners.contains(owner) {
            return;
        }
        let input_id = item.id().map(|id| id.to_string());
        if let Some(id) = &input_id {
            if self.removed_inputs.contains(id) {
                return;
            }
            match self.inputs.get(id) {
                Some(ImplicitInput::Completed) => {
                    self.inputs.remove(id);
                    return;
                }
                Some(ImplicitInput::Raw(_)) => return,
                None => {}
            }
        }
        let index = self.raw.last_key_value().map_or(0, |(index, _)| index + 1);
        if let Some(id) = &input_id {
            self.inputs.insert(id.clone(), ImplicitInput::Raw(index));
        }
        self.raw.insert(index, RawBoundary {
            visible,
            owner: (!owner.is_empty()).then(|| owner.to_owned()),
            input_id,
        });
    }

    fn complete(&mut self, id: &str, new_owner: bool) {
        if let Some(ImplicitInput::Raw(index)) = self.inputs.remove(id) {
            self.raw.remove(&index);
            // Mail recorded after the raw prompt still follows it.
            if new_owner {
                for (_, boundary) in self.raw.range_mut(index..) {
                    boundary.visible += 1;
                }
            }
        } else {
            self.inputs.insert(id.to_owned(), ImplicitInput::Completed);
        }
    }

    fn retire_input(&mut self, id: String) {
        self.inputs.remove(&id);
        self.removed_inputs.insert(id);
    }

    pub fn remove_owner(&mut self, id: &str) {
        self.removed_owners.insert(id.to_owned());
        if let Some(input) = self.opening_inputs.remove(id) {
            self.retire_input(input);
        }
    }

    pub fn rejects_overlay(&self, id: &str, live: &Self) -> bool {
        self.removed_owner(id)
            || live.opening_inputs.get(id).is_some_and(|input| self.removed_inputs.contains(input))
    }

    pub fn removed_owner(&self, id: &str) -> bool {
        self.removed_owners.contains(id)
    }

    /// The live index can be a suffix of the persisted prefix, extend it, or
    /// both. Anchor hidden records to the next visible live turn, never to a
    /// position in the listener's shorter local history.
    pub fn overlay(
        &mut self,
        live: Self,
        live_order: &[String],
        positions: &HashMap<String, usize>,
        persisted_len: usize,
        turns: &HashMap<String, Turn>,
        eligible: &mut std::collections::HashSet<String>,
    ) {
        self.removed_owners.extend(live.removed_owners);
        self.removed_inputs.extend(live.removed_inputs);
        for (owner, input) in live.opening_inputs {
            if positions.get(&owner).is_some_and(|&position| position >= persisted_len) {
                self.opening_inputs.insert(owner, input);
            }
        }
        // A completion can promote a prepared raw prompt to a new visible
        // turn. Unlike complete() below, the listener could not advance
        // intervening mail if it started after the prompt.
        let mut promoted = Vec::new();
        let mut unpaired = Vec::new();
        for id in live_order {
            if !self.raw.is_empty() && let Some(turn) = turns.get(id) {
                for item in &turn.items {
                    if matches!(item, ThreadItem::UserMessage { .. })
                        && matches!(self.inputs.get(item.id()), Some(ImplicitInput::Raw(_)))
                    {
                        let position = positions[id];
                        let new_owner = position >= persisted_len && promoted.last() != Some(&position);
                        if new_owner {
                            promoted.push(position);
                            if matches!(live.inputs.get(item.id()), Some(ImplicitInput::Completed)) {
                                unpaired.push(position);
                            }
                        }
                        self.complete(item.id(), new_owner);
                    }
                }
            }
        }
        for (id, input) in &live.inputs {
            if matches!(input, ImplicitInput::Completed) && !self.removed_inputs.contains(id) {
                self.inputs.entry(id.clone()).or_insert(ImplicitInput::Completed);
            }
        }
        if live.raw.is_empty() {
            return;
        }
        // A stable input ID identifies the same record even when the live
        // suffix lacks turns following it. Anonymous mail has only its slot.
        let identity = |raw: &RawBoundary| (raw.input_id.is_none().then_some(raw.visible), raw.input_id.clone());
        let mut overlap = HashMap::new();
        for raw in self.raw.values() {
            *overlap.entry(identity(raw)).or_insert(0usize) += 1;
        }
        let mut combined: Vec<_> = std::mem::take(&mut self.raw).into_values().collect();
        for mut raw in live.raw.into_values() {
            raw.visible = live_order.get(raw.visible..).unwrap_or_default().iter()
                .find_map(|id| positions.get(id)).copied().unwrap_or(positions.len());
            if raw.owner.as_ref().is_some_and(|id| self.removed_owners.contains(id))
                || raw.input_id.as_ref().is_some_and(|id| self.removed_inputs.contains(id)
                    || matches!(self.inputs.get(id), Some(ImplicitInput::Completed)))
            {
                continue;
            }
            // New owners append in live order. Promotions before this slot
            // are already counted. A live pairing can leave anonymous mail
            // before its prompt on both sides; check that overlap after only
            // the known split pairs, before advancing live-only mail.
            if !promoted.is_empty() {
                let slot = raw.visible;
                let advance = |positions: &[usize]| {
                    slot + (positions.len() - positions.partition_point(|p| *p < slot))
                };
                raw.visible = advance(&unpaired);
                if raw.input_id.is_some() || overlap.get(&identity(&raw)).is_none_or(|n| *n == 0) {
                    raw.visible = advance(&promoted);
                }
            }
            if let Some(count) = overlap.get_mut(&identity(&raw))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            if let Some(owner) = raw.owner.as_ref()
                && positions.get(owner).is_some_and(|position| *position < persisted_len)
            {
                // The raw event arrived before the listener had a visible
                // owner. The installed index now supplies that owner.
                eligible.insert(owner.clone());
                continue;
            }
            combined.push(raw);
        }
        combined.sort_by_key(|raw| raw.visible);
        for (index, raw) in combined.into_iter().enumerate() {
            if let Some(id) = &raw.input_id
                && (matches!(self.inputs.get(id), Some(ImplicitInput::Raw(_)))
                    || matches!(live.inputs.get(id), Some(ImplicitInput::Raw(_))))
            {
                self.inputs.insert(id.clone(), ImplicitInput::Raw(index));
            }
            self.raw.insert(index, raw);
        }
    }

    pub fn retained_len(
        &mut self,
        mut visible: usize,
        mut remaining: usize,
        eligible: impl Fn(usize) -> bool,
    ) -> usize {
        while remaining > 0 {
            if self.raw.last_key_value().is_some_and(|(_, raw)| raw.visible == visible) {
                if let Some((_, raw)) = self.raw.pop_last() {
                    self.removed_owners.extend(raw.owner);
                    if let Some(input) = raw.input_id {
                        self.retire_input(input);
                    }
                }
                remaining -= 1;
            } else if visible > 0 {
                visible -= 1;
                if eligible(visible) {
                    remaining -= 1;
                }
            } else {
                break;
            }
        }
        visible
    }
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

    pub fn take_implicit_rollback_boundaries(&mut self) -> ImplicitRollbackBoundaries {
        std::mem::take(&mut self.implicit_raw_boundaries)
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

    pub fn is_rollback_eligible_turn(&self, turn_id: &str) -> bool {
        self.rollback_eligible_turn_ids.contains(turn_id)
    }

    /// Committed model input may have no completed user item, as with mailbox
    /// delivery. Live history supplies the owner from its event envelope.
    /// Eligibility never creates or reopens the owner in either history view.
    pub fn record_raw_user_turn_boundary(&mut self, turn_id: &str, item: &ResponseItem) -> bool {
        if !Self::is_raw_instruction(item) {
            return false;
        }
        if let Some(index) = self.turn_index(turn_id) {
            self.mark_raw_instruction(index);
        }
        true
    }

    fn mark_raw_instruction(&mut self, index: usize) {
        let id = &self.turn_at(index).id;
        if !self.is_rollback_eligible_turn(id) {
            self.rollback_eligible_turn_ids.insert(id.clone());
            // A rebuilt live index receives rollback eligibility through
            // the returned change set, including for mail-only turns.
            self.record_changed_turn(index);
        }
    }

    fn is_raw_instruction(item: &ResponseItem) -> bool {
        match item {
            ResponseItem::AgentMessage { .. } => true,
            ResponseItem::Message { id: Some(id), role, .. } => {
                role == "user" && id.starts_with("msg_user_")
            }
            _ => false,
        }
    }

    fn record_rollout_instruction(&mut self, item: &ResponseItem) {
        if !Self::is_raw_instruction(item) {
            return;
        }
        if let Some(pending) = &self.current_turn
            && pending.opened_explicitly && !pending.closed_by_abort
        {
            self.mark_raw_instruction(self.turns.len());
            return;
        }
        let visible = self.turns.len() + usize::from(self.current_turn.is_some());
        self.implicit_raw_boundaries.record_raw(visible, item.turn_id().unwrap_or_default(), item);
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

    fn handle_item_started(&mut self, payload: &ItemStartedEvent) {
        // User and streamed text/reasoning are materialized on completion. The
        // live stream owns their partial contents until then.
        if matches!(
            &payload.item,
            CoreItem::UserMessage(_) | CoreItem::AgentMessage(_) | CoreItem::Reasoning(_)
        ) {
            return;
        }
        self.handle_materialized_item_lifecycle(payload.thread_id, &payload.turn_id, &payload.item);
    }

    fn handle_item_completed(&mut self, payload: &ItemCompletedEvent) {
        // Legacy history may have a canonical user input without a start.
        // A raw message by itself is never proof of a visible submission.
        if let CoreItem::UserMessage(user) = &payload.item
            && user.id.starts_with("msg_user_")
            && !payload.turn_id.is_empty()
            && self.current_turn.as_ref().is_none_or(|turn| turn.closed_by_abort || !turn.opened_explicitly)
        {
            let new_owner = !self.contains_turn(&payload.turn_id);
            if new_owner && !self.implicit_raw_boundaries.removed_owners.contains(&payload.turn_id)
                && !self.implicit_raw_boundaries.removed_inputs.contains(&user.id)
            {
                self.implicit_raw_boundaries.opening_inputs.insert(payload.turn_id.clone(), user.id.clone());
                self.finish_current_turn();
                self.current_turn = Some(self.new_turn(
                    payload.turn_id.clone(), TurnStatus::InProgress, None, false,
                ));
                self.record_changed_turn(self.turns.len());
            }
            if self.contains_turn(&payload.turn_id) {
                self.implicit_raw_boundaries.complete(&user.id, new_owner);
            }
        }
        if let CoreItem::AgentMessage(agent) = &payload.item
            && !has_visible_agent_message(agent)
        {
            return;
        }
        self.handle_materialized_item_lifecycle(payload.thread_id, &payload.turn_id, &payload.item);
    }

    fn handle_materialized_item_lifecycle(
        &mut self,
        thread_id: codex_protocol::ThreadId,
        turn_id: &str,
        item: &CoreItem,
    ) {
        if matches!(item, CoreItem::UserMessage(_)) && self.contains_turn(turn_id) {
            self.rollback_eligible_turn_ids.insert(turn_id.to_string());
        }
        // Review finalization can run before the worker publishes TurnStarted.
        // The canonical exit carries its admitted owner even on that path.
        if matches!(item, CoreItem::ExitedReviewMode(_))
            && !turn_id.is_empty()
            && !self.contains_turn(turn_id)
            && !self.implicit_raw_boundaries.removed_owners.contains(turn_id)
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
        let source = item;
        let mut item = self.materialize_item(source);
        if (!self.omit_tool_payloads || self.capture_summary_sources)
            && let ThreadItem::UserMessage { is_turn_start, .. } = &mut item
        {
            *is_turn_start = crate::event_mapping::turn_start_marker(thread_id, source);
        }
        self.upsert_item_in_turn_id(turn_id, item);
    }

    fn handle_error(&mut self, payload: &ErrorEvent) {
        if !payload.affects_turn_status() {
            return;
        }
        if let Some(pending) = self.current_turn.as_mut() {
            // An explicit abort already closed this turn; it stays current only
            // to collect late items. As after `turn_complete`, a later unscoped
            // error belongs to another request (for example, a rejected
            // follow-up turn start) and must not relabel the aborted outcome.
            if pending.closed_by_abort {
                return;
            }
            pending.turn.status = TurnStatus::Failed;
            if !self.omit_page_payloads {
                pending.turn.error = Some(turn_error_from_event(payload.clone()));
            }
            self.record_changed_turn(self.turns.len());
        }
    }

    fn handle_turn_aborted(&mut self, payload: &TurnAbortedEvent) {
        if payload.turn_id.is_none() && payload.reason != TurnAbortReason::ProcessLost {
            self.implicit_raw_boundaries.inputs.clear();
        }
        // Only an open occurrence may inherit an unscoped legacy abort.
        let index = match payload.turn_id.as_deref() {
            Some(id) => self.turn_index(id),
            None => self.current_turn.as_ref().filter(|pending| !pending.closed_by_abort)
                .map(|_| self.turns.len()),
        };
        let Some(index) = index else { return };
        self.record_changed_turn(index);
        let turn = if index == self.turns.len() {
            let pending = self.current_turn.as_mut().unwrap_or_else(|| unreachable!("active abort owner"));
            pending.closed_by_abort = true;
            &mut pending.turn
        } else {
            &mut self.turns[index]
        };
        turn.status = turn_abort_status(&payload.reason);
        if turn.status != TurnStatus::Failed {
            turn.error = None;
        }
        turn.completed_at = payload.completed_at;
        turn.duration_ms = payload.duration_ms;
        turn.timing = (!self.omit_page_payloads)
            .then(|| payload.timing.as_deref().cloned())
            .flatten();
        turn.surfaced_result = None;
        // A process loss can bypass the core paired-lifecycle close. Mirror
        // its unreported wait outcome without inventing child statuses.
        for (position, item) in turn.items.iter_mut().enumerate() {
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

    /// ID-keyed indexes cannot distinguish two simultaneously retained turns.
    /// A later rollback cannot repair an already merged incremental index.
    pub fn ensure_unambiguous_turn_ids(&self) -> std::io::Result<()> {
        if self.ambiguous_turn_ids {
            return Err(ambiguous_turn_id_error());
        }
        Ok(())
    }

    fn handle_turn_started(&mut self, payload: &TurnStartedEvent) {
        self.implicit_raw_boundaries.inputs.clear();
        self.finish_current_turn();
        self.ambiguous_turn_ids |= self.finished_turn_indexes.contains_key(&payload.turn_id);
        let turn = self.new_turn(
            payload.turn_id.clone(),
            TurnStatus::InProgress,
            payload.started_at,
            /*opened_explicitly*/ true,
        );
        self.record_changed_turn(self.turns.len());
        self.current_turn = Some(turn);
    }

    fn close_turn(&mut self, turn_id: &str) -> Option<usize> {
        // Resolve first: a reused ID must close the active occurrence rather
        // than the earliest retained one.
        let index = self.turn_index(turn_id)?;
        if index == self.turns.len() {
            self.finish_current_turn();
        }
        Some(index)
    }

    fn handle_turn_complete(&mut self, payload: &TurnCompleteEvent) {
        let Some(index) = self.close_turn(&payload.turn_id) else { return };
        let turn = &mut self.turns[index];
        if let Some(error) = &payload.error {
            turn.status = TurnStatus::Failed;
            turn.error = (!self.omit_page_payloads).then(|| turn_error_from_event(error.clone()));
        } else {
            match turn.status {
                TurnStatus::InProgress | TurnStatus::Completed => turn.status = TurnStatus::Completed,
                TurnStatus::Interrupted | TurnStatus::Failed => {}
            }
        }
        turn.completed_at = payload.completed_at;
        turn.duration_ms = payload.duration_ms;
        turn.timing = (!self.omit_page_payloads)
            .then(|| payload.timing.as_deref().cloned())
            .flatten();
        turn.surfaced_result = (!self.omit_page_payloads)
            .then(|| payload.surfaced_result.clone())
            .flatten();
        self.record_changed_turn(index);
    }

    fn handle_thread_rollback(&mut self, payload: &ThreadRolledBackEvent) {
        let remaining = usize::try_from(payload.num_turns).unwrap_or(usize::MAX);
        if remaining == 0 {
            return;
        }
        self.finish_current_turn();
        let retained_len = self.implicit_raw_boundaries.retained_len(
            self.turns.len(), remaining,
            |i| self.rollback_eligible_turn_ids.contains(&self.turns[i].id),
        );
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
            self.implicit_raw_boundaries.remove_owner(&turn.id);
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
        if let Some(pending) = self.current_turn.take() {
            let position = self.turns.len();
            self.finished_turn_indexes.entry(pending.turn.id.clone()).or_default().push(position);
            self.finished_item_indexes.push(pending.item_indexes);
            self.turns.push(pending.turn);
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
            turn: Turn {
                id,
                items: Vec::new(),
                items_view: TurnItemsView::Full,
                error: None,
                status,
                started_at,
                completed_at: None,
                duration_ms: None,
                timing: None,
                surfaced_result: None,
            },
            item_indexes: HashMap::new(),
            opened_explicitly,
            closed_by_abort: false,
            rollout_start_index: self.current_rollout_index,
        }
    }

    fn upsert_item_in_turn_id(&mut self, turn_id: &str, item: ThreadItem) {
        if let Some(turn) = self.current_turn.as_mut().filter(|pending| pending.turn.id == turn_id) {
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

    fn turn_at(&self, index: usize) -> &Turn {
        if index == self.turns.len() {
            &self.current_turn.as_ref().unwrap_or_else(|| unreachable!("active turn owner")).turn
        } else {
            &self.turns[index]
        }
    }

    fn item_at(&self, location: ItemLocation) -> &ThreadItem {
        &self.turn_at(location.turn).items[location.item]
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

impl PendingTurn {
    fn upsert_item(&mut self, item: ThreadItem) -> usize {
        if let Some(&index) = self.item_indexes.get(item.id()) {
            replace_turn_item(&mut self.turn.items[index], item);
            index
        } else {
            let index = self.turn.items.len();
            self.item_indexes.insert(item.id().to_string(), index);
            self.turn.items.push(item);
            index
        }
    }
}
