use codex_app_server_protocol_types::review_output_text;
use codex_app_server_protocol_types::CollabAgentTool;
use codex_app_server_protocol_types::CollabAgentToolCallStatus;
use codex_app_server_protocol_types::SurfacedToolResult;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError as V2TurnError;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::TurnTiming;
use codex_app_server_protocol_types::UserInput;
use codex_app_server_protocol_types::web_search_action_from_core;
use codex_protocol::items::parse_hook_prompt_message;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::AgentReasoningEvent;
use codex_protocol::protocol::AgentReasoningRawContentEvent;
use codex_protocol::protocol::CompactedItem;
use codex_protocol::protocol::ContextCompactedEvent;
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
use codex_protocol::protocol::UserMessageEvent;
use std::collections::HashMap;
use tracing::warn;
use uuid::Uuid;

mod changes;
mod collaboration;
mod tools;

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
///
/// Explicit lifecycle events preserve the original turn identifiers; legacy
/// histories without those boundaries receive deterministic rollout-based IDs.
pub fn build_turns_from_rollout_items(items: &[RolloutItem]) -> Vec<Turn> {
    build_turns_from_rollout_items_with_items_view(items, TurnItemsView::Full)
}

/// Replay the same structural history while omitting tool payloads that this view cannot return.
/// Item slots remain present until replay finishes: legacy boundaries, synthetic IDs,
/// rollback and late scoped updates all depend on their identities and positions.
pub fn build_turns_from_rollout_items_with_items_view<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
) -> Vec<Turn> {
    build_turns_from_rollout_items_with_observer(items, items_view, |_, _, _| {})
}

/// Observe the structural replay before and after each item, while its exact
/// rollback ownership and implicit turn positions are still available.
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
    let mut mirror = RolloutLegacyMirror::default();
    let mut rollout = Vec::new();
    for item in items {
        structure.handle_borrowed_rollout_item(item, &mut mirror);
        rollout.push(item);
    }
    structure.finish_current_turn();
    let total = structure.turns.len();
    let range = window(total);
    if range.is_empty() {
        return (Vec::new(), total);
    }
    let mut hydrate = vec![false; rollout.len()];
    let sources = structure.page_sources.take().expect("page source tracking");
    for source in sources.into_iter().skip(range.start).take(range.len()).flatten() {
        hydrate[source] = true;
    }
    drop(structure);

    // Apply the same reducer so selected turns keep legacy ordering, canonical
    // fields merged by late events, and the original synthetic IDs. Unselected
    // events still participate in structural/ownership decisions.
    let mut builder = ThreadHistoryBuilder::new();
    let mut mirror = RolloutLegacyMirror::default();
    for (item, hydrate) in rollout.into_iter().zip(hydrate) {
        builder.omit_tool_payloads = !hydrate;
        builder.omit_page_payloads = !hydrate;
        builder.handle_borrowed_rollout_item(item, &mut mirror);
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
    let mut mirror = RolloutLegacyMirror::default();
    for item in items {
        observe(&builder, item, /*applied*/ false);
        builder.handle_borrowed_rollout_item(item, &mut mirror);
        observe(&builder, item, /*applied*/ true);
        if let RolloutItem::EventMsg(event) = item {
            if let Some(location) = builder.summary_source_location.take() {
                message_sources.insert(location, event);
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
                    let source = message_sources[&LegacyItemLocation { turn: position, item }];
                    let id = turn.items[item].id();
                    match source {
                        EventMsg::ItemCompleted(completion) => ThreadItem::from(completion.item.clone()),
                        EventMsg::UserMessage(payload) => ThreadItem::UserMessage {
                            id: id.to_string(),
                            client_id: payload.client_id.clone(),
                            content: ThreadHistoryBuilder::build_user_inputs(payload),
                        },
                        EventMsg::AgentMessage(payload) => ThreadItem::AgentMessage {
                            id: id.to_string(), text: payload.message.clone(),
                            phase: payload.phase.clone(), interruption: None,
                        },
                        _ => unreachable!("summary message source"),
                    }
                }).collect();
            }
        }
        turn.items_view = items_view;
    }
    (turns, total)
}



fn is_background_exec(event: &EventMsg) -> bool {
    matches!(event, EventMsg::ExecCommandOutputDelta(_) | EventMsg::ExecCommandEnd(_))
}

/// Replay already borrows each rollout event. Keep the source and consumption
/// positions instead of cloning text just in case a legacy mirror follows it.
#[derive(Default)]
struct RolloutLegacyMirror<'a> {
    completion: Option<&'a ItemCompletedEvent>,
    next_summary: usize,
    next_content: usize,
}

impl<'a> RolloutLegacyMirror<'a> {
    fn suppress_or_prepare(&mut self, event: &'a EventMsg, builder: &mut ThreadHistoryBuilder) -> bool {
        use codex_protocol::items::AgentMessageContent;
        use codex_protocol::items::TurnItem as CoreItem;
        if let Some(completion) = self.completion.take() {
            if is_background_exec(event)
                && matches!(
                    &completion.item,
                    CoreItem::UserMessage(_)
                        | CoreItem::AgentMessage(_)
                        | CoreItem::Reasoning(_)
                        | CoreItem::ContextCompaction(_)
                        | CoreItem::WebSearch(_)
                        | CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_))
                )
            {
                self.completion = Some(completion);
                return false;
            }
            match (&completion.item, event) {
                (CoreItem::AgentMessage(item), EventMsg::AgentMessage(payload))
                    if item.interruption.is_none() && has_visible_agent_message(item)
                        && item.phase == payload.phase
                        && item.content.get(self.next_content).is_some_and(
                            |AgentMessageContent::Text { text }| *text == payload.message,
                        ) =>
                {
                    self.next_content += 1;
                    if self.next_content < item.content.len() {
                        self.completion = Some(completion);
                    }
                    return true;
                }
                (CoreItem::Reasoning(item), EventMsg::AgentReasoning(payload))
                    if item.summary_text.get(self.next_summary) == Some(&payload.text) =>
                {
                    self.next_summary += 1;
                    if self.next_summary < item.summary_text.len() || self.next_content < item.raw_content.len() {
                        self.completion = Some(completion);
                    }
                    return true;
                }
                (CoreItem::Reasoning(item), EventMsg::AgentReasoningRawContent(payload))
                    if self.next_summary == item.summary_text.len()
                        && item.raw_content.get(self.next_content) == Some(&payload.text) =>
                {
                    self.next_content += 1;
                    if self.next_content < item.raw_content.len() {
                        self.completion = Some(completion);
                    }
                    return true;
                }
                (CoreItem::UserMessage(_), EventMsg::UserMessage(_))
                | (CoreItem::McpToolCall(_), EventMsg::McpToolCallEnd(_))
                | (CoreItem::ImageGeneration(_), EventMsg::ImageGenerationEnd(_))
                | (CoreItem::SubAgentActivity(_), EventMsg::SubAgentActivity(_))
                | (CoreItem::ContextCompaction(_), EventMsg::ContextCompacted(_))
                | (
                    CoreItem::WebSearch(_)
                        | CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)),
                    EventMsg::WebSearchEnd(_),
                ) => builder.capture_legacy_mirror(completion),
                _ => {}
            }
        }
        if let EventMsg::ItemCompleted(completion) = event
            && !matches!(completion.item, CoreItem::FileChange(_))
        {
            self.completion = Some(completion);
            self.next_summary = 0;
            self.next_content = 0;
        }
        false
    }
}

fn has_visible_agent_message(item: &codex_protocol::items::AgentMessageItem) -> bool {
    item.interruption.is_some() || item.content.iter().any(|content| match content {
        codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
    })
}

enum LegacyItemMirror {
    ContextCompaction,
    Item(ThreadItem),
    AgentMessage {
        content: std::vec::IntoIter<String>,
        phase: Option<MessagePhase>,
    },
    SubAgentActivity(codex_protocol::items::SubAgentActivityItem),
    Reasoning {
        summary: std::vec::IntoIter<String>,
        content: std::vec::IntoIter<String>,
    },
    FileChange {
        id: String,
        turn_id: String,
    },
    McpToolCall(String),
    ImageGeneration(String),
}

#[derive(PartialEq)]
enum LegacyToolFamily {
    Mcp,
    WebSearch,
    ImageGeneration,
    Collab(CollabAgentTool),
}

impl LegacyToolFamily {
    fn of(item: &ThreadItem) -> Option<Self> {
        match item {
            ThreadItem::McpToolCall { .. } => Some(Self::Mcp),
            ThreadItem::WebSearch(_) => Some(Self::WebSearch),
            ThreadItem::ImageGeneration(_) => Some(Self::ImageGeneration),
            ThreadItem::CollabAgentToolCall { tool, .. } => Some(Self::Collab(tool.clone())),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LegacyItemLocation {
    turn: usize,
    item: usize,
}

pub struct ThreadHistoryBuilder {
    omit_tool_payloads: bool,
    // Page replays also elide otherwise unreturned turn metadata and tool state.
    omit_page_payloads: bool,
    page_sources: Option<Vec<Vec<usize>>>,
    capture_summary_sources: bool,
    summary_source_location: Option<LegacyItemLocation>,
    turns: Vec<Turn>,
    // Keep the earliest retained owner when a legacy rollout reuses a turn ID.
    finished_turn_indexes: HashMap<String, Vec<usize>>,
    finished_item_indexes: Vec<HashMap<String, usize>>,
    // Only families with unscoped legacy ends need a cross-turn lookup.
    finished_tool_items: HashMap<String, Vec<LegacyItemLocation>>,
    current_turn: Option<PendingTurn>,
    next_item_index: i64,
    pending_legacy_item_mirror: Option<LegacyItemMirror>,
    pending_legacy_user_mirror: Option<UserMessageEvent>,
    rollback_eligible_turn_ids: std::collections::HashSet<String>,
    legacy_inter_agent_mail: codex_context_fragments::LegacyInterAgentMailReader,
    // Remember only removed unscoped tool identities so end-only legacy compatibility
    // cannot resurrect an operation that an explicit rollback discarded.
    rolled_back_tool_ids: std::collections::HashSet<String>,
    rolled_back_turn_ids: std::collections::HashSet<String>,
    retained_turn_override: Option<String>,
    replaying_rollout_item: bool,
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
    /// Identity of unscoped completions retained by live history's external index.
    pub fn legacy_tool_end_call_id(event: &EventMsg) -> Option<&str> {
        Self::legacy_collab_end_identity(event).map(|(id, _)| id).or_else(|| match event {
            EventMsg::McpToolCallEnd(value) => Some(value.call_id.as_str()),
            EventMsg::WebSearchEnd(value) => Some(value.call_id.as_str()),
            EventMsg::ImageGenerationEnd(value) => Some(value.call_id.as_str()),
            _ => None,
        })
    }

    pub fn has_unscoped_legacy_end(item: &ThreadItem) -> bool {
        LegacyToolFamily::of(item).is_some()
    }

    pub fn legacy_tool_end_matches(event: &EventMsg, item: &ThreadItem) -> bool {
        if let Some((call_id, operation)) = Self::legacy_collab_end_identity(event) {
            return matches!(item, ThreadItem::CollabAgentToolCall { id, tool, .. }
                if id == call_id && *tool == operation);
        }
        match (event, item) {
            (EventMsg::McpToolCallEnd(value), ThreadItem::McpToolCall { id, .. }) => id == &value.call_id,
            (EventMsg::WebSearchEnd(value), ThreadItem::WebSearch(item)) => item.id == value.call_id,
            (EventMsg::ImageGenerationEnd(value), ThreadItem::ImageGeneration(item)) => item.id == value.call_id,
            _ => false,
        }
    }

    /// Legacy ends have no turn ID; every collaboration family needs the same
    /// retained-owner and rollback checks as Wait.
    pub fn legacy_collab_end_identity(event: &EventMsg) -> Option<(&str, CollabAgentTool)> {
        match event {
            EventMsg::CollabAgentSpawnEnd(p) => Some((&p.call_id, CollabAgentTool::SpawnAgent)),
            EventMsg::CollabAgentInteractionEnd(p) => {
                Some((&p.call_id, CollabAgentTool::SendInput))
            }
            EventMsg::CollabWaitingEnd(p) => Some((&p.call_id, CollabAgentTool::Wait)),
            EventMsg::CollabCloseEnd(p) => Some((&p.call_id, CollabAgentTool::CloseAgent)),
            EventMsg::CollabResumeEnd(p) => Some((&p.call_id, CollabAgentTool::ResumeAgent)),
            _ => None,
        }
    }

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
            finished_tool_items: HashMap::new(),
            current_turn: None,
            next_item_index: 1,
            pending_legacy_item_mirror: None,
            pending_legacy_user_mirror: None,
            rollback_eligible_turn_ids: std::collections::HashSet::new(),
            legacy_inter_agent_mail: Default::default(),
            rolled_back_tool_ids: std::collections::HashSet::new(),
            rolled_back_turn_ids: std::collections::HashSet::new(),
            retained_turn_override: None,
            replaying_rollout_item: false,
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

    /// The live listener supplies the envelope's turn ID; raw payloads do not
    /// carry it themselves. Return eligibility even if an external index owns
    /// the turn, but never materialize an unknown/rolled-back owner here.
    pub fn record_raw_user_turn_boundary(
        &mut self,
        turn_id: &str,
        item: &codex_protocol::models::ResponseItem,
    ) -> bool {
        let eligible = codex_context_fragments::is_user_turn_boundary(item);
        if eligible && self.contains_turn(turn_id) {
            self.rollback_eligible_turn_ids.insert(turn_id.to_string());
        }
        eligible
    }

    fn mark_user_turn(&mut self) {
        let id = self.ensure_turn().id.clone();
        self.rollback_eligible_turn_ids.insert(id);
        self.record_changed_turn(self.turns.len());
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

    /// Shared reducer for persisted rollout replay and in-memory current-turn
    /// tracking used by running thread resume/rejoin.
    ///
    /// This function should handle all EventMsg variants that can be persisted in a rollout file.
    /// See `should_persist_event_msg` in `codex-rs/rollout/src/policy.rs`.
    pub fn handle_event(&mut self, event: &EventMsg) {
        self.apply_event(event, /*capture_owned_mirror*/ true);
    }

    fn apply_event(&mut self, event: &EventMsg, capture_owned_mirror: bool) {
        // Background command events can interleave with a canonical completion
        // and its legacy mirror without ending their match.
        let is_background_exec = is_background_exec(event);
        if !is_background_exec
            && let Some(mirror) = self.pending_legacy_user_mirror.take()
            && let EventMsg::UserMessage(payload) = event
            && payload.client_id == mirror.client_id
            && payload.message == mirror.message
            && payload.images == mirror.images
            && payload.image_details == mirror.image_details
            && payload.local_images == mirror.local_images
            && payload.local_image_details == mirror.local_image_details
            && payload.text_elements == mirror.text_elements
        {
            return;
        }
        let keep_item_mirror = is_background_exec && matches!(
            &self.pending_legacy_item_mirror,
            Some(
                LegacyItemMirror::AgentMessage { .. }
                    | LegacyItemMirror::Reasoning { .. }
                    | LegacyItemMirror::ContextCompaction
                    | LegacyItemMirror::Item(ThreadItem::WebSearch(_))
            )
        );
        if !keep_item_mirror && let Some(mut item) = self.pending_legacy_item_mirror.take() {
            let is_mirror = match (&mut item, event) {
                (LegacyItemMirror::AgentMessage { content, phase }, EventMsg::AgentMessage(payload))
                    if payload.phase == *phase && content.as_slice().first().is_some_and(|text| text == &payload.message) => {
                    content.next();
                    true
                }
                (LegacyItemMirror::SubAgentActivity(item), EventMsg::SubAgentActivity(payload)) =>
                    item.id == payload.event_id && item.agent_thread_id == payload.agent_thread_id
                        && item.agent_path == payload.agent_path && item.kind == payload.kind,
                (LegacyItemMirror::ContextCompaction, EventMsg::ContextCompacted(_)) => true,
                (LegacyItemMirror::Item(ThreadItem::WebSearch(item)), EventMsg::WebSearchEnd(payload)) => {
                    item.id == payload.call_id
                        && item.query == payload.query
                        && item.action == Some(web_search_action_from_core(payload.action.clone()))
                }
                (LegacyItemMirror::Reasoning { summary, .. }, EventMsg::AgentReasoning(payload))
                    if summary.as_slice().first().is_some_and(|text| text == &payload.text) =>
                {
                    summary.next();
                    true
                }
                (LegacyItemMirror::Reasoning { summary, content }, EventMsg::AgentReasoningRawContent(payload))
                    if summary.len() == 0 && content.as_slice().first().is_some_and(|text| text == &payload.text) =>
                {
                    content.next();
                    true
                }
                (LegacyItemMirror::FileChange { id, turn_id }, EventMsg::PatchApplyEnd(payload)) => {
                    // Old mirror events could omit the owner; retain adjacent ID-only
                    // matching for those records, but never ignore a supplied owner.
                    *id == payload.call_id && (payload.turn_id.is_empty() || *turn_id == payload.turn_id)
                }
                (LegacyItemMirror::McpToolCall(id), EventMsg::McpToolCallEnd(payload)) => id.as_str() == payload.call_id.as_str(),
                (LegacyItemMirror::ImageGeneration(id), EventMsg::ImageGenerationEnd(payload)) => id.as_str() == payload.call_id.as_str(),
                _ => false,
            };
            if is_mirror {
                if matches!(&item, LegacyItemMirror::Reasoning { summary, content } if summary.len() > 0 || content.len() > 0)
                    || matches!(&item, LegacyItemMirror::AgentMessage { content, .. } if content.len() > 0) {
                    self.pending_legacy_item_mirror = Some(item);
                }
                return;
            }
        }
        match event {
            EventMsg::UserMessage(payload) => self.handle_user_message(payload),
            EventMsg::AgentMessage(payload) => {
                self.handle_agent_message(&payload.message, payload.phase.clone())
            }
            EventMsg::AgentReasoning(payload) => self.handle_agent_reasoning(payload),
            EventMsg::AgentReasoningRawContent(payload) => {
                self.handle_agent_reasoning_raw_content(payload)
            }
            EventMsg::WebSearchBegin(payload) => self.handle_web_search_begin(payload),
            EventMsg::WebSearchEnd(payload) => self.handle_web_search_end(payload),
            EventMsg::ExecCommandBegin(payload) => self.handle_exec_command_begin(payload),
            EventMsg::ExecCommandEnd(payload) => self.handle_exec_command_end(payload),
            EventMsg::ApplyPatchApprovalRequest(payload) => {
                self.handle_apply_patch_approval_request(payload)
            }
            EventMsg::PatchApplyBegin(payload) => self.handle_patch_apply_begin(payload),
            EventMsg::PatchApplyEnd(payload) => self.handle_patch_apply_end(payload),
            EventMsg::DynamicToolCallRequest(payload) => {
                self.handle_dynamic_tool_call_request(payload)
            }
            EventMsg::DynamicToolCallResponse(payload) => {
                self.handle_dynamic_tool_call_response(payload)
            }
            EventMsg::McpToolCallBegin(payload) => self.handle_mcp_tool_call_begin(payload),
            EventMsg::McpToolCallEnd(payload) => self.handle_mcp_tool_call_end(payload),
            EventMsg::ViewImageToolCall(payload) => self.handle_view_image_tool_call(payload),
            EventMsg::ImageGenerationBegin(payload) => self.handle_image_generation_begin(payload),
            EventMsg::ImageGenerationEnd(payload) => self.handle_image_generation_end(payload),
            EventMsg::CollabAgentSpawnBegin(payload) => {
                self.handle_collab_agent_spawn_begin(payload)
            }
            EventMsg::CollabAgentSpawnEnd(payload) => self.handle_collab_agent_spawn_end(payload),
            EventMsg::CollabAgentInteractionBegin(payload) => {
                self.handle_collab_agent_interaction_begin(payload)
            }
            EventMsg::CollabAgentInteractionEnd(payload) => {
                self.handle_collab_agent_interaction_end(payload)
            }
            EventMsg::SubAgentActivity(payload) => self.handle_sub_agent_activity(payload),
            EventMsg::CollabWaitingBegin(payload) => self.handle_collab_waiting_begin(payload),
            EventMsg::CollabWaitingEnd(payload) => self.handle_collab_waiting_end(payload),
            EventMsg::CollabCloseBegin(payload) => self.handle_collab_close_begin(payload),
            EventMsg::CollabCloseEnd(payload) => self.handle_collab_close_end(payload),
            EventMsg::CollabResumeBegin(payload) => self.handle_collab_resume_begin(payload),
            EventMsg::CollabResumeEnd(payload) => self.handle_collab_resume_end(payload),
            EventMsg::ContextCompacted(payload) => self.handle_context_compacted(payload),
            EventMsg::EnteredReviewMode(payload) => self.handle_entered_review_mode(payload),
            EventMsg::ExitedReviewMode(payload) => self.handle_exited_review_mode(payload),
            EventMsg::ItemStarted(payload) => self.handle_item_started(payload),
            EventMsg::ItemCompleted(payload) => self.handle_item_completed(payload, capture_owned_mirror),
            EventMsg::HookStarted(_) | EventMsg::HookCompleted(_) => {}
            EventMsg::Error(payload) => self.handle_error(payload),
            EventMsg::TokenCount(_) => {}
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
            EventMsg::ExecCommandBegin(value) => Some(value.turn_id.as_str()),
            EventMsg::ExecCommandEnd(value) => Some(value.turn_id.as_str()),
            EventMsg::ApplyPatchApprovalRequest(value) => Some(value.turn_id.as_str()),
            EventMsg::PatchApplyBegin(value) => Some(value.turn_id.as_str()),
            EventMsg::PatchApplyEnd(value) => Some(value.turn_id.as_str()),
            EventMsg::DynamicToolCallRequest(value) => Some(value.turn_id.as_str()),
            EventMsg::DynamicToolCallResponse(value) => Some(value.turn_id.as_str()),
            EventMsg::TurnComplete(value) | EventMsg::ImportedTurnClosed(value) => {
                Some(value.turn_id.as_str())
            }
            EventMsg::TurnAborted(value) => value.turn_id.as_deref(),
            EventMsg::EnteredReviewMode(value) => value.turn_id.as_deref(),
            EventMsg::ExitedReviewMode(value) => value.turn_id.as_deref(),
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

    fn scoped_item_location(&self, turn_id: &str, item_id: &str) -> Option<LegacyItemLocation> {
        if let Some(turn) = self.current_turn.as_ref().filter(|turn| turn_id.is_empty() || turn.id == turn_id) {
            let item = *turn.item_indexes.get(item_id)?;
            return Some(LegacyItemLocation { turn: self.turns.len(), item });
        }
        if turn_id.is_empty() {
            return None;
        }
        let turn = self.finished_turn_index(turn_id)?;
        let item = self.finished_item_index(turn, item_id)?;
        Some(LegacyItemLocation { turn, item })
    }

    /// Reduce a late scoped event against a turn retained by an external index.
    /// Moves its item buffer temporarily, rather than retaining or cloning a
    /// second copy of the index's completed history. The current turn and mirror
    /// suppression state remain owned by this reducer.
    pub fn handle_event_with_retained_turn(
        &mut self,
        event: &EventMsg,
        turn: &mut Turn,
    ) -> ThreadHistoryChangeSet {
        assert!(
            Self::scoped_event_turn_id(event) == Some(turn.id.as_str())
                || turn.items.iter().any(|item| Self::legacy_tool_end_matches(event, item))
        );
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
        self.apply_rollout_item(item, /*capture_owned_mirror*/ true, /*suppress_event*/ false);
    }

    fn handle_borrowed_rollout_item<'a>(&mut self, item: &'a RolloutItem, mirror: &mut RolloutLegacyMirror<'a>) {
        let suppress_event = match item {
            RolloutItem::EventMsg(event) => mirror.suppress_or_prepare(event, self),
            _ => false,
        };
        self.apply_rollout_item(item, /*capture_owned_mirror*/ false, suppress_event);
    }

    fn apply_rollout_item(&mut self, item: &RolloutItem, capture_owned_mirror: bool, suppress_event: bool) {
        self.current_rollout_index = self.next_rollout_index;
        self.next_rollout_index += 1;
        self.replaying_rollout_item = true;
        let legacy_inter_agent_mail = self.legacy_inter_agent_mail.observe(item).is_some();
        match item {
            RolloutItem::EventMsg(event) => {
                if !suppress_event {
                    self.apply_event(event, capture_owned_mirror);
                }
            }
            RolloutItem::Compacted(payload) => self.handle_compacted(payload),
            RolloutItem::ResponseItem(item) => {
                self.handle_response_item(item);
                // Mail recorded before typed delivery is rollback-eligible input,
                // exactly like a typed `InterAgentCommunication` record.
                if legacy_inter_agent_mail {
                    self.mark_user_turn();
                }
            }
            RolloutItem::InterAgentCommunication(_) => self.mark_user_turn(),
            RolloutItem::InterAgentCommunicationMetadata { .. }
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
        self.replaying_rollout_item = false;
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

    fn handle_response_item(&mut self, item: &codex_protocol::models::ResponseItem) {
        if codex_context_fragments::is_user_turn_boundary(item) {
            // Raw-only old histories lack explicit/user-event boundaries. Keep
            // their user units, but never split modern turns or legacy mirrors.
            if self.current_turn.as_ref().is_some_and(|turn| {
                !turn.opened_explicitly
                    && turn.raw_user_boundary
                    && !turn
                        .items
                        .iter()
                        .any(|item| matches!(item, ThreadItem::UserMessage { .. }))
            }) {
                self.finish_current_turn();
            }
            self.mark_user_turn();
            self.ensure_turn().raw_user_boundary = true;
        }
        let codex_protocol::models::ResponseItem::Message {
            role, content, id, ..
        } = item
        else {
            return;
        };

        if role != "user" {
            return;
        }

        let Some(hook_prompt) = parse_hook_prompt_message(id.as_deref(), content) else {
            return;
        };

        if self.omit_tool_payloads {
            self.upsert_item_in_current_turn(Self::omitted_tool_item(hook_prompt.id));
            return;
        }
        self.upsert_item_in_current_turn(ThreadItem::HookPrompt {
            id: hook_prompt.id,
            fragments: hook_prompt
                .fragments
                .into_iter()
                .map(codex_app_server_protocol_types::HookPromptFragment::from)
                .collect(),
        });
    }

    fn handle_user_message(&mut self, payload: &UserMessageEvent) {
        // User messages should stay in explicitly opened turns. For backward
        // compatibility with older streams that did not open turns explicitly,
        // close any implicit/inactive turn and start a fresh one for this input.
        if let Some(turn) = self.current_turn.as_ref()
            && !turn.opened_explicitly
            && !(turn.items.is_empty() && (turn.saw_compaction || turn.raw_user_boundary))
        {
            self.finish_current_turn();
        }
        let id = self.next_item_id();
        let content = if self.omit_tool_payloads { Vec::new() } else { Self::build_user_inputs(payload) };
        self.mark_user_turn();
        self.push_item_in_current_turn(ThreadItem::UserMessage {
            id,
            client_id: if self.omit_tool_payloads { None } else { payload.client_id.clone() },
            content,
        });
        if let Some(turn) = self.current_turn.as_mut()
            && !turn.opened_explicitly
        {
            turn.status = TurnStatus::InProgress;
            self.record_changed_turn(self.turns.len());
        }
    }

    fn handle_agent_message(&mut self, text: &str, phase: Option<MessagePhase>) {
        if text.is_empty() {
            return;
        }

        let id = self.next_item_id();
        let terminal_legacy_message = matches!(phase, None | Some(MessagePhase::FinalAnswer));
        let text = if self.omit_tool_payloads { String::new() } else { text.to_string() };
        self.push_item_in_current_turn(ThreadItem::AgentMessage { id, text, phase, interruption: None });
        if let Some(turn) = self.current_turn.as_mut()
            && !turn.opened_explicitly
            && turn.status == TurnStatus::InProgress
            && terminal_legacy_message
        {
            turn.status = TurnStatus::Completed;
            self.record_changed_turn(self.turns.len());
        }
    }

    fn handle_agent_reasoning(&mut self, payload: &AgentReasoningEvent) {
        if payload.text.is_empty() {
            return;
        }
        let mut text = if self.omit_tool_payloads { String::new() } else { payload.text.clone() };

        let omit_tool_payloads = self.omit_tool_payloads;
        let updated_index = {
            let turn = self.ensure_turn();
            if let Some(ThreadItem::Reasoning { summary, .. }) = turn.items.last_mut() {
                if !omit_tool_payloads {
                    summary.push(std::mem::take(&mut text));
                }
                Some(turn.items.len() - 1)
            } else {
                None
            }
        };
        if let Some(item_index) = updated_index {
            self.record_changed_item(self.turns.len(), item_index);
            return;
        }

        // Otherwise, create a new reasoning item.
        let id = self.next_item_id();
        self.push_item_in_current_turn(ThreadItem::Reasoning {
            id,
            summary: if omit_tool_payloads { Vec::new() } else { vec![text] },
            content: Vec::new(),
        });
    }

    fn handle_agent_reasoning_raw_content(&mut self, payload: &AgentReasoningRawContentEvent) {
        if payload.text.is_empty() {
            return;
        }
        let mut text = if self.omit_tool_payloads { String::new() } else { payload.text.clone() };

        let omit_tool_payloads = self.omit_tool_payloads;
        let updated_index = {
            let turn = self.ensure_turn();
            if let Some(ThreadItem::Reasoning { content, .. }) = turn.items.last_mut() {
                if !omit_tool_payloads {
                    content.push(std::mem::take(&mut text));
                }
                Some(turn.items.len() - 1)
            } else {
                None
            }
        };
        if let Some(item_index) = updated_index {
            self.record_changed_item(self.turns.len(), item_index);
            return;
        }

        // Otherwise, create a new reasoning item.
        let id = self.next_item_id();
        self.push_item_in_current_turn(ThreadItem::Reasoning {
            id,
            summary: Vec::new(),
            content: if omit_tool_payloads { Vec::new() } else { vec![text] },
        });
    }

    fn handle_item_started(&mut self, payload: &ItemStartedEvent) {
        // User input becomes canonical on ItemCompleted. A started item may
        // be empty and has no legacy-mirror receipt yet; publishing it here
        // duplicates the legacy UserMessage event in older/live histories.
        if matches!(
            &payload.item,
            codex_protocol::items::TurnItem::UserMessage(_)
        ) {
            return;
        }
        self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item);
    }

    fn handle_item_completed(&mut self, payload: &ItemCompletedEvent, capture_owned_mirror: bool) {
        use codex_protocol::items::TurnItem as CoreItem;
        if capture_owned_mirror {
            self.capture_legacy_mirror(payload);
        }
        match &payload.item {
            CoreItem::AgentMessage(agent) if !has_visible_agent_message(agent) => {}
            CoreItem::FileChange(change) => {
                let item = self.materialize_item(&payload.item);
                self.upsert_item_in_turn_id(&payload.turn_id, item);
                let turn_id = if payload.turn_id.is_empty() {
                    self.current_turn.as_ref().map(|turn| turn.id.clone()).unwrap_or_default()
                } else {
                    payload.turn_id.clone()
                };
                self.pending_legacy_item_mirror = Some(LegacyItemMirror::FileChange {
                    id: change.id.clone(),
                    turn_id,
                });
            }
            CoreItem::AgentMessage(_)
            | CoreItem::Reasoning(_)
            | CoreItem::McpToolCall(_)
            | CoreItem::ImageGeneration(_)
            | CoreItem::SubAgentActivity(_)
            | CoreItem::ContextCompaction(_)
            | CoreItem::WebSearch(_)
            | CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)) => {
                let item = self.materialize_item(&payload.item);
                self.upsert_item_in_turn_id(&payload.turn_id, item);
            }
            _ => self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item),
        }
    }

    fn capture_legacy_mirror(&mut self, payload: &ItemCompletedEvent) {
        use codex_protocol::items::TurnItem as CoreItem;
        self.pending_legacy_item_mirror = match &payload.item {
            CoreItem::UserMessage(item) => {
                self.pending_legacy_user_mirror = Some(item.as_legacy_user_message_event());
                None
            }
            CoreItem::AgentMessage(agent) if agent.interruption.is_none() && has_visible_agent_message(agent) =>
                Some(LegacyItemMirror::AgentMessage {
                    content: agent.content.iter().map(|entry| match entry {
                        codex_protocol::items::AgentMessageContent::Text { text } => text.clone(),
                    }).collect::<Vec<_>>().into_iter(),
                    phase: agent.phase.clone(),
                }),
            CoreItem::Reasoning(item) => Some(LegacyItemMirror::Reasoning {
                summary: item.summary_text.clone().into_iter(),
                content: item.raw_content.clone().into_iter(),
            }),
            CoreItem::McpToolCall(item) => Some(LegacyItemMirror::McpToolCall(item.id.clone())),
            CoreItem::ImageGeneration(item) => Some(LegacyItemMirror::ImageGeneration(item.id.clone())),
            CoreItem::SubAgentActivity(item) => Some(LegacyItemMirror::SubAgentActivity(item.clone())),
            CoreItem::ContextCompaction(_) => Some(LegacyItemMirror::ContextCompaction),
            CoreItem::WebSearch(_)
            | CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)) => {
                Some(LegacyItemMirror::Item(ThreadItem::from(payload.item.clone())))
            }
            _ => None,
        };
    }

    fn handle_materialized_item_lifecycle(
        &mut self,
        turn_id: &str,
        item: &codex_protocol::items::TurnItem,
    ) {
        let is_review_mode_item = matches!(
            item,
            codex_protocol::items::TurnItem::EnteredReviewMode(_)
                | codex_protocol::items::TurnItem::ExitedReviewMode(_)
        );
        let should_upsert = match item {
            codex_protocol::items::TurnItem::Plan(plan) => !plan.text.is_empty(),
            codex_protocol::items::TurnItem::Sleep(_)
            | codex_protocol::items::TurnItem::HookPrompt(_)
            | codex_protocol::items::TurnItem::CommandExecution(_)
            | codex_protocol::items::TurnItem::UserMessage(_)
            | codex_protocol::items::TurnItem::ImageView(_)
            | codex_protocol::items::TurnItem::DynamicToolCall(_)
            | codex_protocol::items::TurnItem::CollabAgentToolCall(_)
            | codex_protocol::items::TurnItem::SubAgentActivity(_)
            | codex_protocol::items::TurnItem::Extension(_)
            | codex_protocol::items::TurnItem::ContextCompaction(_)
            | codex_protocol::items::TurnItem::EnteredReviewMode(_)
            | codex_protocol::items::TurnItem::ExitedReviewMode(_) => true,
            codex_protocol::items::TurnItem::AgentMessage(_)
            | codex_protocol::items::TurnItem::Reasoning(_)
            | codex_protocol::items::TurnItem::WebSearch(_)
            | codex_protocol::items::TurnItem::ImageGeneration(_)
            | codex_protocol::items::TurnItem::FileChange(_)
            | codex_protocol::items::TurnItem::McpToolCall(_) => false,
        };

        if should_upsert {
            let current_owner = turn_id.is_empty().then(|| self.ensure_turn().id.clone());
            let turn_id = current_owner.as_deref().unwrap_or(turn_id);
            if matches!(item, codex_protocol::items::TurnItem::UserMessage(_))
                && self.contains_turn(turn_id)
            {
                self.rollback_eligible_turn_ids.insert(turn_id.to_string());
            }
            let item = self.materialize_item(item);
            if is_review_mode_item {
                self.upsert_review_mode_item(Some(turn_id), item);
            } else {
                self.upsert_item_in_turn_id(turn_id, item);
            }
        }
    }

    fn handle_context_compacted(&mut self, _payload: &ContextCompactedEvent) {
        let id = self.next_item_id();
        // The deprecated ContextCompacted event carries no detail; v2 turn items
        // populate these fields at the compaction site instead.
        self.push_item_in_current_turn(ThreadItem::ContextCompaction {
            id,
            tokens_before: None,
            tokens_after: None,
            omitted_image_count: None,
            retained_image_count: None,
            omitted_text: None,
        });
    }

    fn handle_entered_review_mode(
        &mut self,
        payload: &codex_protocol::protocol::EnteredReviewModeEvent,
    ) {
        if self.omit_tool_payloads {
            let id = payload.item_id.clone().unwrap_or_else(|| self.next_item_id());
            self.upsert_review_mode_item(payload.turn_id.as_deref(), Self::omitted_tool_item(id));
            return;
        }
        let review = payload
            .user_facing_hint
            .clone()
            .unwrap_or_else(|| "Review requested.".to_string());
        let id = payload
            .item_id
            .clone()
            .unwrap_or_else(|| self.next_item_id());
        self.upsert_review_mode_item(
            payload.turn_id.as_deref(),
            ThreadItem::EnteredReviewMode { id, review },
        );
    }

    fn handle_exited_review_mode(
        &mut self,
        payload: &codex_protocol::protocol::ExitedReviewModeEvent,
    ) {
        if self.omit_tool_payloads {
            let id = payload.item_id.clone().unwrap_or_else(|| self.next_item_id());
            self.upsert_review_mode_item(payload.turn_id.as_deref(), Self::omitted_tool_item(id));
            return;
        }
        let review = review_output_text(payload.review_output.as_ref());
        let id = payload
            .item_id
            .clone()
            .unwrap_or_else(|| self.next_item_id());
        self.upsert_review_mode_item(
            payload.turn_id.as_deref(),
            ThreadItem::ExitedReviewMode { id, review },
        );
    }

    fn upsert_review_mode_item(&mut self, turn_id: Option<&str>, item: ThreadItem) {
        let Some(turn_id) = turn_id.filter(|id| !id.is_empty()) else {
            self.upsert_item_in_current_turn(item);
            return;
        };
        let current_turn_matches = self
            .current_turn
            .as_ref()
            .is_some_and(|turn| turn.id == turn_id);
        if !current_turn_matches && self.finished_turn_index(turn_id).is_none() {
            if self.rolled_back_turn_ids.contains(turn_id)
                || self.current_turn.as_ref().is_some_and(|turn| turn.opened_explicitly)
            {
                return;
            }
            self.finish_current_turn();
            let turn = self.new_turn(Some(turn_id.to_string()));
            self.record_changed_turn(self.turns.len());
            self.current_turn = Some(turn);
        }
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
            if turn.opened_explicitly && turn.closed_by_abort {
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
        if let Some(turn_id) = payload.turn_id.as_deref() {
            // Prefer an exact ID match so we interrupt the turn explicitly targeted by the event.
            if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
                apply_abort(turn);
                let aborted_turn_id = turn.id.clone();
                self.record_changed_turn(self.turns.len());
                self.fail_running_wait_items(&aborted_turn_id);
                return;
            }

            if let Some(turn_index) = self.finished_turn_index(turn_id) {
                let turn = &mut self.turns[turn_index];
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
                let aborted_turn_id = turn.id.clone();
                self.record_changed_turn(turn_index);
                self.fail_running_wait_items(&aborted_turn_id);
                return;
            }

            if !turn_id.is_empty() && self.rolled_back_turn_ids.contains(turn_id) {
                return;
            }
        }

        // Legacy events may lack an ID or explicit turn boundaries. An unknown
        // target must never interrupt a different explicitly opened turn.
        if let Some(turn) = self
            .current_turn
            .as_mut()
            .filter(|turn| payload.turn_id.is_none() || !turn.opened_explicitly)
        {
            apply_abort(turn);
            let aborted_turn_id = turn.id.clone();
            self.record_changed_turn(self.turns.len());
            self.fail_running_wait_items(&aborted_turn_id);
        }
    }

    fn fail_running_wait_items(&mut self, turn_id: &str) {
        let tracking_changes = self.is_tracking_changes();
        let (turn_index, items) =
            if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
                (self.turns.len(), &mut turn.items)
            } else if let Some(index) = self.finished_turn_index(turn_id) {
                (index, &mut self.turns[index].items)
            } else {
                return;
            };
        let mut changed_items = Vec::new();
        for (index, item) in items.iter_mut().enumerate() {
            if let ThreadItem::CollabAgentToolCall {
                tool: CollabAgentTool::Wait,
                status,
                ..
            } = item
                && *status == CollabAgentToolCallStatus::InProgress
            {
                *status = CollabAgentToolCallStatus::Failed;
                if tracking_changes {
                    changed_items.push(index);
                }
            }
        }
        for index in changed_items {
            self.record_changed_item(turn_index, index);
        }
    }

    fn handle_turn_started(&mut self, payload: &TurnStartedEvent) {
        self.finish_current_turn();
        let turn = self
            .new_turn(Some(payload.turn_id.clone()))
            .with_status(TurnStatus::InProgress)
            .with_started_at(payload.started_at)
            .opened_explicitly();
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
            return;
        }

        if !payload.turn_id.is_empty() && self.rolled_back_turn_ids.contains(&payload.turn_id) {
            return;
        }

        // Legacy histories can lack an explicit turn boundary, so retain the
        // historical fallback only for an implicitly opened turn. Never attach
        // an unmatched historical completion to a different explicit active turn
        // (for example, the first new turn in a fork).
        if let Some(current_turn) = self
            .current_turn
            .as_mut()
            .filter(|turn| !turn.opened_explicitly)
        {
            apply_completion(current_turn);
            self.record_changed_turn(self.turns.len());
            self.finish_current_turn();
        }
    }

    /// Marks the current turn as containing a persisted compaction marker.
    ///
    /// This keeps compaction-only legacy turns from being dropped by
    /// `finish_current_turn` when they have no renderable items and were not
    /// explicitly opened.
    fn handle_compacted(&mut self, _payload: &CompactedItem) {
        self.ensure_turn().saw_compaction = true;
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
            for (index, item) in turn.items.iter().enumerate() {
                if LegacyToolFamily::of(item).is_some() {
                    self.rolled_back_tool_ids.insert(item.id().to_string());
                    Self::unindex_tool_item(
                        &mut self.finished_tool_items,
                        item.id(),
                        LegacyItemLocation { turn: position, item: index },
                    );
                }
            }
        }
        self.finished_item_indexes.truncate(retained_len);
        self.turns.truncate(retained_len);
        if let Some(sources) = self.page_sources.as_mut() {
            sources.truncate(retained_len);
        }

        let item_count: usize = self.turns.iter().map(|t| t.items.len()).sum();
        self.next_item_index = i64::try_from(item_count.saturating_add(1)).unwrap_or(i64::MAX);
    }

    fn finish_current_turn(&mut self) {
        if let Some(mut turn) = self.current_turn.take() {
            if turn.items.is_empty()
                && !turn.opened_explicitly
                && !turn.saw_compaction
                && !self.is_rollback_eligible_turn(&turn.id)
            {
                if let Some(changes) = self.active_change_set.as_mut() {
                    changes.changed_turns.shift_remove(&self.turns.len());
                }
                if let Some(sources) = self.page_sources.as_mut() {
                    sources.truncate(self.turns.len());
                }
                return;
            }
            let position = self.turns.len();
            for (index, item) in turn.items.iter().enumerate() {
                if LegacyToolFamily::of(item).is_some() {
                    self.finished_tool_items.entry(item.id().to_string()).or_default()
                        .push(LegacyItemLocation { turn: position, item: index });
                }
            }
            self.finished_turn_indexes.entry(turn.id.clone()).or_default().push(position);
            self.finished_item_indexes.push(std::mem::take(&mut turn.item_indexes));
            self.turns.push(Turn::from(turn));
        }
    }

    fn new_turn(&mut self, id: Option<String>) -> PendingTurn {
        let id = id.unwrap_or_else(|| {
            if !self.replaying_rollout_item {
                Uuid::now_v7().to_string()
            } else {
                format!("rollout-{}", self.current_rollout_index)
            }
        });
        PendingTurn {
            id,
            next_synthetic_item_index: 1,
            items: Vec::new(),
            item_indexes: HashMap::new(),
            error: None,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            timing: None,
            surfaced_result: None,
            opened_explicitly: false,
            closed_by_abort: false,
            saw_compaction: false,
            raw_user_boundary: false,
            rollout_start_index: self.current_rollout_index,
        }
    }

    fn ensure_turn(&mut self) -> &mut PendingTurn {
        if self.current_turn.is_none() {
            let turn = self.new_turn(/*id*/ None);
            self.record_changed_turn(self.turns.len());
            self.current_turn = Some(turn);
        }

        if let Some(turn) = self.current_turn.as_mut() {
            return turn;
        }

        unreachable!("current turn must exist after initialization");
    }

    fn push_item_in_current_turn(&mut self, item: ThreadItem) {
        let turn = self.ensure_turn();
        let index = turn.items.len();
        turn.item_indexes
            .entry(item.id().to_string())
            .or_insert(index);
        turn.items.push(item);
        self.record_changed_item(self.turns.len(), index);
    }

    fn upsert_item_in_turn_id(&mut self, turn_id: &str, item: ThreadItem) {
        if turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
            return;
        }
        if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
            let index = turn.upsert_item(item);
            self.record_changed_item(self.turns.len(), index);
        } else if let Some(turn_index) = self.finished_turn_index(turn_id) {
            let index = self.finished_item_index(turn_index, item.id())
                .unwrap_or(self.turns[turn_index].items.len());
            self.store_item_at(LegacyItemLocation { turn: turn_index, item: index }, item);
        } else {
            warn!(
                item_id = item.id(),
                "dropping turn-scoped item for unknown turn id `{turn_id}`"
            );
        }
    }

    fn upsert_item_in_current_turn(&mut self, item: ThreadItem) {
        if let ThreadItem::CollabAgentToolCall {
            id, tool, status, ..
        } = &item
            && *status != CollabAgentToolCallStatus::InProgress
        {
            // Receiver lifecycle cannot replace an authoritative call outcome.
            // Resolve unscoped legacy ends just as Wait does, including late
            // ends, ambiguous reused IDs and identities removed by rollback.
            if let Ok(owner) = self.legacy_collab_end_owner(id, tool.clone()) {
                self.store_legacy_collab_end(owner, item);
            }
            return;
        }
        let index = self.ensure_turn().upsert_item(item);
        self.record_changed_item(self.turns.len(), index);
    }

    fn unindex_tool_item(
        index: &mut HashMap<String, Vec<LegacyItemLocation>>,
        id: &str,
        location: LegacyItemLocation,
    ) {
        if let Some(locations) = index.get_mut(id) {
            locations.retain(|candidate| *candidate != location);
            if locations.is_empty() {
                index.remove(id);
            }
        }
    }

    // Ok(None) permits the historical end-only fallback. An ambiguous or
    // rolled-back identity must never create or overwrite an unrelated item.
    fn legacy_tool_owner(
        &self,
        id: &str,
        family: LegacyToolFamily,
    ) -> Result<Option<LegacyItemLocation>, ()> {
        let matches = |item: &ThreadItem| {
            item.id() == id
                && LegacyToolFamily::of(item).is_some_and(|candidate| candidate == family)
        };
        if let Some(retained_id) = &self.retained_turn_override {
            // The external live index lends this turn for one event only.
            let turn = self.turns.len() - 1;
            debug_assert_eq!(&self.turns[turn].id, retained_id);
            return Ok(self.turns[turn].items.iter().position(matches)
                .map(|item| LegacyItemLocation { turn, item }));
        }
        let current = self.current_turn.as_ref().and_then(|turn| {
            let &item = turn.item_indexes.get(id)?;
            matches(&turn.items[item]).then_some(LegacyItemLocation { turn: self.turns.len(), item })
        });
        let mut owners = current.into_iter().chain(
            self.finished_tool_items.get(id).into_iter().flatten().copied()
                .filter(|&location| matches(self.item_at(location))),
        );
        let owner = owners.next();
        if owners.next().is_some() || (owner.is_none() && self.rolled_back_tool_ids.contains(id)) {
            return Err(());
        }
        Ok(owner)
    }

    fn item_at(&self, location: LegacyItemLocation) -> &ThreadItem {
        if location.turn == self.turns.len() {
            &self.current_turn.as_ref().expect("active item owner").items[location.item]
        } else {
            &self.turns[location.turn].items[location.item]
        }
    }

    fn store_item_at(&mut self, location: LegacyItemLocation, item: ThreadItem) {
        let LegacyItemLocation { turn, item: index } = location;
        if turn == self.turns.len() {
            replace_turn_item(&mut self.current_turn.as_mut().expect("active item owner").items[index], item);
        } else {
            let turn = &mut self.turns[turn];
            let owned = self.finished_item_indexes.get_mut(location.turn);
            let items = &mut turn.items;
            let old_indexed = items.get(index).and_then(LegacyToolFamily::of).is_some();
            let new_indexed = LegacyToolFamily::of(&item).is_some();
            if owned.is_some() && old_indexed != new_indexed {
                if new_indexed {
                    self.finished_tool_items.entry(item.id().to_string()).or_default().push(location);
                } else {
                    Self::unindex_tool_item(&mut self.finished_tool_items, item.id(), location);
                }
            }
            if let Some(previous) = items.get_mut(index) {
                replace_turn_item(previous, item);
            } else {
                if let Some(indexes) = owned {
                    indexes.insert(item.id().to_string(), index);
                }
                items.push(item);
            }
        }
        self.record_changed_item(turn, index);
    }

    /// Resolve unscoped legacy tool completions without contaminating a newer turn.
    fn upsert_legacy_tool_end(&mut self, mut item: ThreadItem, family: LegacyToolFamily) {
        let Ok(owner) = self.legacy_tool_owner(item.id(), family) else {
            return;
        };
        if let Some(location) = owner {
            match (&mut item, self.item_at(location)) {
                (ThreadItem::ImageGeneration(new), ThreadItem::ImageGeneration(old)) => {
                    new.provider_usage = old.provider_usage.clone();
                }
                (ThreadItem::WebSearch(new), ThreadItem::WebSearch(old))
                    if new.query == old.query && new.action == old.action =>
                {
                    new.status = old.status.clone();
                    new.error = old.error.clone();
                }
                _ => {}
            }
            self.store_item_at(location, item);
        } else {
            self.upsert_item_in_current_turn(item);
        }
    }

    fn legacy_collab_end_owner(
        &self,
        id: &str,
        tool: CollabAgentTool,
    ) -> Result<Option<LegacyItemLocation>, ()> {
        let owner = self.legacy_tool_owner(id, LegacyToolFamily::Collab(tool))?;
        // A legacy end cannot replace an authoritative terminal outcome.
        if owner.is_some_and(|location| !matches!(
            self.item_at(location),
            ThreadItem::CollabAgentToolCall { status: CollabAgentToolCallStatus::InProgress, .. }
        )) {
            return Err(());
        }
        Ok(owner)
    }

    fn store_legacy_collab_end(&mut self, owner: Option<LegacyItemLocation>, item: ThreadItem) {
        if let Some(location) = owner {
            self.store_item_at(location, item);
        } else {
            let index = self.ensure_turn().upsert_item(item);
            self.record_changed_item(self.turns.len(), index);
        }
    }

    /// Legacy begin events carry only a call id. Extension tools emit their canonical
    /// started item first, so replacing it would erase that item's state.
    fn current_turn_has_item(&self, item_id: &str) -> bool {
        self.current_turn
            .as_ref()
            .is_some_and(|turn| turn.item_indexes.contains_key(item_id))
    }

    fn is_tracking_changes(&self) -> bool {
        self.active_change_set.is_some()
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
            let location = LegacyItemLocation { turn: turn_index, item: item_index };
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

    fn next_item_id(&mut self) -> String {
        if let Some(turn) = self.current_turn.as_mut()
            && turn.opened_explicitly
        {
            // A live suffix and full replay have different global positions.
            // Explicit turn identity and its own ordinal do not depend on them.
            let id = format!("item-{}-{}", turn.id, turn.next_synthetic_item_index);
            turn.next_synthetic_item_index += 1;
            return id;
        }
        let id = format!("item-{}", self.next_item_index);
        self.next_item_index += 1;
        id
    }

    fn build_user_inputs(payload: &UserMessageEvent) -> Vec<UserInput> {
        let mut content = Vec::new();
        if !payload.message.trim().is_empty() {
            content.push(UserInput::Text {
                text: payload.message.clone(),
                text_elements: payload
                    .text_elements
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect(),
            });
        }
        if let Some(images) = &payload.images {
            for (idx, image) in images.iter().enumerate() {
                content.push(UserInput::Image {
                    url: image.clone(),
                    detail: payload.image_details.get(idx).copied().flatten(),
                });
            }
        }
        for (idx, path) in payload.local_images.iter().enumerate() {
            content.push(UserInput::LocalImage {
                path: path.clone(),
                detail: payload.local_image_details.get(idx).copied().flatten(),
            });
        }
        content
    }

    fn omitted_tool_item(id: String) -> ThreadItem {
        ThreadItem::Plan { id, text: String::new() }
    }

    fn materialize_item(&self, item: &codex_protocol::items::TurnItem) -> ThreadItem {
        use codex_protocol::items::TurnItem as CoreItem;
        if !self.omit_tool_payloads {
            // Settled file bodies are a live delivery detail that legacy rollouts
            // never replay. Retaining them would hold every before/after copy for
            // the thread's lifetime and return them all from a loaded resume.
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
            CoreItem::WebSearch(_)
            | CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)) => {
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
            CoreItem::ContextCompaction(_) => ThreadItem::ContextCompaction {
                id: item.id(), tokens_before: None, tokens_after: None,
                omitted_image_count: None, retained_image_count: None, omitted_text: None,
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
    // Legacy command events cannot express these relationships. Their updates
    // must not erase identities already supplied by a first-class item event.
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
    next_synthetic_item_index: i64,
    items: Vec<ThreadItem>,
    item_indexes: HashMap<String, usize>,
    error: Option<TurnError>,
    status: TurnStatus,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    timing: Option<TurnTiming>,
    surfaced_result: Option<SurfacedToolResult>,
    /// True when this turn originated from an explicit `turn_started`/`turn_complete`
    /// boundary, so we preserve it even if it has no renderable items.
    opened_explicitly: bool,
    /// True once a `turn_aborted` event closed this turn. It may stay current
    /// to collect late items, but later unscoped errors belong to other requests.
    closed_by_abort: bool,
    /// True when this turn includes a persisted `RolloutItem::Compacted`, which
    /// should keep the turn from being dropped even without normal items.
    saw_compaction: bool,
    raw_user_boundary: bool,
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

    fn opened_explicitly(mut self) -> Self {
        self.opened_explicitly = true;
        self
    }

    fn with_status(mut self, status: TurnStatus) -> Self {
        self.status = status;
        self
    }

    fn with_started_at(mut self, started_at: Option<i64>) -> Self {
        self.started_at = started_at;
        self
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

