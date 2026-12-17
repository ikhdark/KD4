use codex_app_server_protocol_types::McpToolCallStatus;
use codex_app_server_protocol_types::SurfacedToolResult;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError as V2TurnError;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::TurnTiming;
use codex_app_server_protocol_types::WebSearchItem;
use codex_extension_items::image_generation::ImageGenerationItem;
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

use changes::ThreadHistoryChangeAccumulator;
pub use changes::ThreadHistoryChangeSet;
pub use changes::ThreadHistoryItemChange;
pub use changes::ThreadHistoryTurnChange;

pub fn turn_abort_status(reason: &TurnAbortReason) -> TurnStatus {
    match reason {
        TurnAbortReason::InternalError | TurnAbortReason::ProcessLost => TurnStatus::Failed,
        _ => TurnStatus::Interrupted,
    }
}

/// Convert persisted [`RolloutItem`] entries into a sequence of [`Turn`] values.
pub fn build_turns_from_rollout_items(items: &[RolloutItem]) -> Vec<Turn> {
    build_turns_from_rollout_items_with_items_view(items, TurnItemsView::Full)
}

/// Replay the same structural history while omitting tool payloads that this view cannot return.
/// Item slots remain present until replay finishes: rollback and late scoped
/// updates depend on their identities and positions.
pub fn build_turns_from_rollout_items_with_items_view<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
) -> Vec<Turn> {
    build_turns_from_rollout_items_with_observer(items, items_view, |_, _, _| {})
}

/// Observe the structural replay before and after each item, while its exact
/// rollback ownership and turn positions are still available.
pub fn build_turns_from_rollout_items_with_observer<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    observe: impl FnMut(&ThreadHistoryBuilder, &'a RolloutItem, bool),
) -> Vec<Turn> {
    build_rollout_turn_window(items, items_view, observe, |length| 0..length).0
}

/// Select the initial page before hydrating retained item payloads.
pub fn build_first_turns_page_from_rollout_items<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    limit: usize,
    descending: bool,
) -> (Vec<Turn>, bool) {
    let window = |length: usize| {
        if descending {
            length.saturating_sub(limit)..length
        } else {
            0..length.min(limit)
        }
    };
    let (mut turns, total) = if items_view == TurnItemsView::Full {
        build_full_rollout_page(items, window)
    } else {
        build_rollout_turn_window(items, items_view, |_, _, _| {}, window)
    };
    if descending {
        turns.reverse();
    }
    (turns, total > limit)
}

fn build_full_rollout_page<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    window: impl FnOnce(usize) -> std::ops::Range<usize>,
) -> (Vec<Turn>, usize) {
    // Late events and rollback can revise already-finished turns, so collect
    // event sources by their actual projected owner before choosing the page.
    let mut structure = ThreadHistoryBuilder::new();
    structure.omit_tool_payloads = true;
    structure.omit_page_payloads = true;
    structure.page_sources = Some(Vec::new());
    let mut rollout = Vec::new();
    for item in items {
        structure.handle_rollout_item(item);
        rollout.push(item);
    }
    structure.finish_current_turn();
    let total = structure.turns.len();
    let range = window(total);
    if range.is_empty() {
        return (Vec::new(), total);
    }
    let mut hydrate = vec![false; rollout.len()];
    let Some(sources) = structure.page_sources.take() else {
        unreachable!("page source tracking");
    };
    for source in sources.into_iter().skip(range.start).take(range.len()).flatten() {
        hydrate[source] = true;
    }
    drop(structure);

    // Apply the same reducer so selected turns keep canonical item order and
    // ownership, including late updates. Unselected events still participate in
    // structural and ownership decisions.
    let mut builder = ThreadHistoryBuilder::new();
    for (item, hydrate) in rollout.into_iter().zip(hydrate) {
        builder.omit_tool_payloads = !hydrate;
        builder.omit_page_payloads = !hydrate;
        builder.handle_rollout_item(item);
    }
    let turns = builder.finish();
    debug_assert_eq!(turns.len(), total);
    (turns.into_iter().skip(range.start).take(range.len()).collect(), total)
}

fn build_rollout_turn_window<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    mut observe: impl FnMut(&ThreadHistoryBuilder, &'a RolloutItem, bool),
    window: impl FnOnce(usize) -> std::ops::Range<usize>,
) -> (Vec<Turn>, usize) {
    let mut builder = ThreadHistoryBuilder::new();
    builder.omit_tool_payloads = items_view != TurnItemsView::Full;
    builder.capture_summary_sources = items_view == TurnItemsView::Summary;
    let mut message_sources = HashMap::new();
    for item in items {
        observe(&builder, item, /*applied*/ false);
        builder.handle_rollout_item(item);
        observe(&builder, item, /*applied*/ true);
        if let RolloutItem::EventMsg(event) = item {
            if let EventMsg::ItemCompleted(completion) = event
                && let Some(location) = builder.summary_source_location.take()
            {
                message_sources.insert(location, &completion.item);
            }
            if matches!(event, EventMsg::ThreadRolledBack(_)) {
                message_sources.retain(|location, _| location.turn < builder.turns.len());
            }
        }
    }
    let projected = builder.finish();
    let total = projected.len();
    let range = window(total);
    let mut turns = if range.start == 0 && range.end == total {
        projected
    } else {
        projected.into_iter().skip(range.start).take(range.len()).collect()
    };
    for (position, turn) in (range.start..).zip(&mut turns) {
        if items_view != TurnItemsView::Full {
            turn.timing = None;
        }
        match items_view {
            TurnItemsView::Full => {}
            TurnItemsView::NotLoaded => turn.items = Vec::new(),
            TurnItemsView::Summary => {
                let user = turn.items.iter().position(|item| matches!(item, ThreadItem::UserMessage { .. }));
                let agent = turn.items.iter().rposition(|item| matches!(item, ThreadItem::AgentMessage { interruption: None, .. }))
                    .filter(|&index| user.is_none_or(|user| turn.items[user].id() != turn.items[index].id()));
                turn.items = user.into_iter().chain(agent).map(|item| {
                    let source = message_sources[&ItemLocation { turn: position, item }];
                    ThreadItem::from((*source).clone())
                }).collect();
            }
        }
        turn.items_view = items_view;
    }
    (turns, total)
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
                self.handle_turn_complete(payload);
                if let Some(index) = self.finished_turn_index(&payload.turn_id) {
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
            | RolloutItem::SessionDiagnostics(_)
            | RolloutItem::SamplingBoundary(_)
            | RolloutItem::ReasoningGeneration(_)
            | RolloutItem::TurnContext(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::AdditionalContextState { .. }
            | RolloutItem::SessionMeta(_) => {}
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
        let Some(turn_id) = payload.turn_id.as_deref() else {
            return;
        };
        if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
            apply_abort(turn);
            self.record_changed_turn(self.turns.len());
        } else if let Some(turn_index) = self.finished_turn_index(turn_id) {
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
            self.record_changed_turn(turn_index);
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

    fn skeletal_web_search(id: String) -> ThreadItem {
        ThreadItem::WebSearch(WebSearchItem {
            id,
            status: None,
            error: None,
            query: String::new(),
            action: None,
        })
    }

    fn skeletal_mcp_call(id: String) -> ThreadItem {
        ThreadItem::McpToolCall {
            id,
            server: String::new(),
            tool: String::new(),
            status: McpToolCallStatus::InProgress,
            arguments: serde_json::Value::Null,
            app_context: None,
            mcp_app_resource_uri: None,
            plugin_id: None,
            result: None,
            error: None,
            duration_ms: None,
        }
    }

    fn skeletal_image_generation(id: String) -> ThreadItem {
        ThreadItem::ImageGeneration(ImageGenerationItem {
            id,
            status: String::new(),
            revised_prompt: None,
            result: None,
            error: None,
            saved_path: None,
            provider_usage: None,
        })
    }

    fn omitted_tool_item(id: String) -> ThreadItem {
        ThreadItem::OmittedTool { id }
    }

    fn materialize_item(&self, item: &CoreItem) -> ThreadItem {
        if !self.omit_tool_payloads {
            // Settled file bodies are a live delivery detail, not retained
            // history. A loaded resume should not return every before/after
            // copy from the thread's lifetime.
            if let CoreItem::FileChange(file_change) = item
                && file_change.effects.is_some()
            {
                return ThreadItem::from(CoreItem::FileChange(
                    codex_protocol::items::FileChangeItem {
                        id: file_change.id.clone(),
                        effects: None,
                        environment: file_change.environment.clone(),
                        changes: file_change.changes.clone(),
                        status: file_change.status.clone(),
                        auto_approved: file_change.auto_approved,
                        stdout: file_change.stdout.clone(),
                        stderr: file_change.stderr.clone(),
                    },
                ));
            }
            return ThreadItem::from(item.clone());
        }
        match item {
            CoreItem::UserMessage(user) => ThreadItem::UserMessage {
                id: user.id.clone(), client_id: None, content: Vec::new(),
            },
            CoreItem::AgentMessage(agent) => ThreadItem::AgentMessage {
                id: agent.id.clone(), text: String::new(), phase: None,
                interruption: agent.interruption.as_ref().map(|_| String::new()),
            },
            CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)) => {
                if self.omit_page_payloads {
                    Self::skeletal_web_search(item.id())
                } else {
                    ThreadItem::from(item.clone())
                }
            }
            CoreItem::McpToolCall(call) => Self::skeletal_mcp_call(call.id.clone()),
            CoreItem::ImageGeneration(call) => Self::skeletal_image_generation(call.id.clone()),
            CoreItem::Extension(codex_extension_items::ExtensionItem::ImageGeneration(call)) => {
                Self::skeletal_image_generation(call.id.clone())
            }
            CoreItem::ContextCompaction(compaction) => ThreadItem::ContextCompaction {
                id: compaction.id.clone(),
                status: compaction.status,
                tokens_before: None,
                tokens_after: None,
                omitted_image_count: None,
                retained_image_count: None,
                omitted_text: None,
            },
            CoreItem::Reasoning(_) => ThreadItem::Reasoning {
                id: item.id(), summary: Vec::new(), content: Vec::new(),
            },
            CoreItem::CollabAgentToolCall(call) => ThreadItem::CollabAgentToolCall {
                id: call.id.clone(), tool: call.tool.into(), status: call.status.into(),
                sender_thread_id: String::new(), receiver_thread_ids: Vec::new(),
                prompt: None, model: None, reasoning_effort: None, agents_states: HashMap::new(),
            },
            _ => Self::omitted_tool_item(item.id()),
        }
    }
}

fn replace_turn_item(existing: &mut ThreadItem, mut item: ThreadItem) {
    // Keep command lineage that may have been available only at start, while
    // the scoped terminal item owns the outcome.
    if let (
        ThreadItem::CommandExecution {
            output_metadata,
            parent_call_id,
            parent_cell_id,
            runtime_tool_call_id,
            execution_id,
            ..
        },
        ThreadItem::CommandExecution {
            output_metadata: previous_metadata,
            parent_call_id: previous_parent,
            parent_cell_id: previous_cell,
            runtime_tool_call_id: previous_runtime,
            execution_id: previous_execution,
            ..
        },
    ) = (&mut item, &mut *existing)
    {
        if output_metadata.is_none() {
            *output_metadata = previous_metadata.take();
        }
        if parent_call_id.is_none() {
            *parent_call_id = previous_parent.take();
        }
        if parent_cell_id.is_none() {
            *parent_cell_id = previous_cell.take();
        }
        if runtime_tool_call_id.is_none() {
            *runtime_tool_call_id = previous_runtime.take();
        }
        if execution_id.is_none() {
            *execution_id = previous_execution.take();
        }
    }
    *existing = item;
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
