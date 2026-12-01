//! Assistant text parsing and client-visible plan/assistant item lifecycles.
//!
//! Owns buffered text, deferred item starts and durable partial-plan cleanup.
//! Sampling, tool execution and final-answer acceptance remain in the turn loop.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::final_message_candidate_from_output;
use super::update_final_message_candidate;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::stream_events_utils::FinalizedAssistantOutput;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::finalize_non_tool_response_item;
use crate::stream_events_utils::record_completed_response_item_with_finalized_facts;
use codex_protocol::items::PlanItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::PlanDeltaEvent;
use codex_utils_stream_parser::AssistantTextChunk;
use codex_utils_stream_parser::AssistantTextStreamParser;
use codex_utils_stream_parser::ProposedPlanSegment;
use codex_utils_stream_parser::extract_proposed_plan_text;

/// Ephemeral per-response state for streaming a single proposed plan.
/// This is intentionally not persisted or stored in session/state since it
/// only exists while a response is actively streaming. The final plan text
/// is extracted from the completed assistant message.
/// Tracks a single proposed plan item across a streaming response.
struct ProposedPlanItemState {
    item_id: String,
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    runtime: tokio::runtime::Handle,
    started: bool,
    completed: bool,
    /// Text accepted by the canonical event queue, retained if the final item never arrives.
    streamed_text: String,
    streamed_from_item_id: Option<String>,
}

/// Aggregated state used only while streaming a plan-mode response.
/// Includes per-item parsers, deferred agent message bookkeeping, and the plan item lifecycle.
pub(super) struct PlanModeStreamState {
    /// Agent message items started by the model but deferred until we see non-plan text.
    pub(super) pending_agent_message_items: HashMap<String, TurnItem>,
    /// Agent message items whose start notification has been emitted.
    started_agent_message_items: BTreeMap<String, TurnItem>,
    /// Leading whitespace buffered until we see non-whitespace text for an item.
    leading_whitespace_by_item: HashMap<String, String>,
    /// Tracks plan item lifecycle while streaming plan output.
    plan_item_state: ProposedPlanItemState,
}

impl PlanModeStreamState {
    pub(super) fn new(session: &Arc<Session>, turn: &Arc<TurnContext>) -> Self {
        Self {
            pending_agent_message_items: HashMap::new(),
            started_agent_message_items: BTreeMap::new(),
            leading_whitespace_by_item: HashMap::new(),
            plan_item_state: ProposedPlanItemState::new(session, turn),
        }
    }
}

#[derive(Debug, Default)]
pub(in crate::session) struct AssistantMessageStreamParsers {
    plan_mode: bool,
    parsers_by_item: HashMap<String, AssistantTextStreamParser>,
}

pub(super) type ParsedAssistantTextDelta = AssistantTextChunk;

impl AssistantMessageStreamParsers {
    pub(in crate::session) fn new(plan_mode: bool) -> Self {
        Self {
            plan_mode,
            parsers_by_item: HashMap::new(),
        }
    }

    fn parser_mut(&mut self, item_id: &str) -> &mut AssistantTextStreamParser {
        if !self.parsers_by_item.contains_key(item_id) {
            self.parsers_by_item.insert(
                item_id.to_owned(),
                AssistantTextStreamParser::new(self.plan_mode),
            );
        }
        self.parsers_by_item
            .get_mut(item_id)
            .unwrap_or_else(|| unreachable!("stream parser was inserted above"))
    }

    pub(in crate::session) fn seed_item_text(&mut self, item_id: &str, text: &str) -> ParsedAssistantTextDelta {
        if text.is_empty() {
            return ParsedAssistantTextDelta::default();
        }
        self.parser_mut(item_id).push_str(text)
    }

    pub(in crate::session) fn parse_delta(&mut self, item_id: &str, delta: &str) -> ParsedAssistantTextDelta {
        self.parser_mut(item_id).push_str(delta)
    }

    pub(in crate::session) fn finish_item(&mut self, item_id: &str) -> ParsedAssistantTextDelta {
        let Some(mut parser) = self.parsers_by_item.remove(item_id) else {
            return ParsedAssistantTextDelta::default();
        };
        parser.finish()
    }

    fn drain_finished(&mut self) -> Vec<(String, ParsedAssistantTextDelta)> {
        let parsers_by_item = std::mem::take(&mut self.parsers_by_item);
        parsers_by_item
            .into_iter()
            .map(|(item_id, mut parser)| (item_id, parser.finish()))
            .collect()
    }
}

impl ProposedPlanItemState {
    fn new(session: &Arc<Session>, turn: &Arc<TurnContext>) -> Self {
        Self {
            item_id: format!("{}-plan", turn.sub_id),
            session: Arc::clone(session),
            turn: Arc::clone(turn),
            runtime: tokio::runtime::Handle::current(),
            started: false,
            completed: false,
            streamed_text: String::new(),
            streamed_from_item_id: None,
        }
    }

    async fn start(&mut self, sess: &Session, turn_context: &TurnContext) {
        if self.started || self.completed {
            return;
        }
        // The first plan batch owns this state until ItemStarted is published.
        let item = TurnItem::Plan(PlanItem {
            id: self.item_id.clone(),
            text: String::new(),
        });
        sess.emit_turn_item_started(turn_context, &item).await;
        self.started = true;
    }

    async fn push_delta(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        source_item_id: &str,
        delta: &str,
    ) {
        // A delta without a preceding ItemStarted event produces an invalid
        // client-visible item stream. Treat both out-of-phase cases as inert.
        if !self.started || self.completed {
            return;
        }
        if delta.is_empty() {
            return;
        }
        let event = PlanDeltaEvent {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            item_id: self.item_id.clone(),
            delta: delta.to_string(),
        };
        // Use the same dispatch phases as send_event, but account for the
        // canonical receipt before awaiting any follow-up dispatch.
        Box::pin(async {
            let mut published = None;
            let dispatch = sess
                .send_event_before_post_dispatch(
                    turn_context,
                    EventMsg::PlanDelta(event),
                    /*persist*/ true,
                    Some(&mut published),
                )
                .await;
            if published.is_some() {
                self.streamed_text.push_str(delta);
                if self.streamed_from_item_id.as_deref() != Some(source_item_id) {
                    self.streamed_from_item_id = Some(source_item_id.to_owned());
                }
            }
            sess.finish_prepared_event_dispatch(turn_context, dispatch)
                .await;
        })
        .await;
    }

    async fn complete_with_text(&mut self, text: String, start_if_missing: bool) {
        if let Some(publication) = self.queue_completion(text, start_if_missing)
            && let Err(error) = publication.await
        {
            tracing::warn!(turn_id = %self.turn.sub_id, %error, "plan item publication failed");
        }
    }

    fn queue_completion(
        &mut self,
        text: String,
        start_if_missing: bool,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let publication = self.take_completion(text, start_if_missing)?;
        self.queue_item_publications(vec![publication])
    }

    fn take_completion(
        &mut self,
        text: String,
        start_if_missing: bool,
    ) -> Option<(Option<TurnItem>, TurnItem)> {
        if self.completed || (!self.started && !start_if_missing) {
            return None;
        }
        self.completed = true;
        let start = (!self.started).then(|| {
            TurnItem::Plan(PlanItem {
                id: self.item_id.clone(),
                text: String::new(),
            })
        });
        let item = TurnItem::Plan(PlanItem {
            id: self.item_id.clone(),
            text,
        });
        Some((start, item))
    }

    // The terminalizer must wait even if the sampling worker disappears while
    // publishing a start or completion. One task owns the ordered item batch.
    fn queue_item_publications(
        &self,
        publications: Vec<(Option<TurnItem>, TurnItem)>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if publications.is_empty() {
            return None;
        }
        let session = Arc::clone(&self.session);
        let turn = Arc::clone(&self.turn);
        session.durable_history_commits_in_flight.fetch_add(1, Ordering::AcqRel);
        let in_flight = crate::session::DurableHistoryCommitInFlight {
            session: Arc::clone(&session),
        };
        Some(self.runtime.spawn(async move {
            let _in_flight = in_flight;
            for (start, completed) in publications {
                if let Some(start) = start {
                    session.emit_turn_item_started(&turn, &start).await;
                }
                session.emit_turn_item_completed(&turn, completed).await;
            }
        }))
    }
}

/// In plan mode we defer agent message starts until the parser emits non-plan
/// text. The parser buffers each line until it can rule out a tag prefix, so
/// plan-only outputs never show up as empty assistant messages.
async fn maybe_emit_pending_agent_message_start(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanModeStreamState,
    item_id: &str,
) {
    if state.started_agent_message_items.contains_key(item_id) {
        return;
    }
    if let Some(item) = state.pending_agent_message_items.remove(item_id) {
        sess.emit_turn_item_started(turn_context, &item).await;
        state
            .started_agent_message_items
            .insert(item_id.to_string(), item);
    }
}

/// Agent messages are text-only today; concatenate all text entries.
fn agent_message_text(item: &codex_protocol::items::AgentMessageItem) -> String {
    item.content
        .iter()
        .map(|entry| match entry {
            codex_protocol::items::AgentMessageContent::Text { text } => text.as_str(),
        })
        .collect()
}

// A first prose or plan batch can await ItemStarted publication. Retain that
// accepted batch across sampling-worker abort, including the interval where its
// returned state is queued but the caller has not resumed.
struct OwnedPlanStreamState {
    state: Option<PlanModeStreamState>,
    in_flight: Option<crate::session::DurableHistoryCommitInFlight>,
    runtime: tokio::runtime::Handle,
}

impl Drop for OwnedPlanStreamState {
    fn drop(&mut self) {
        let Some(mut state) = self.state.take() else {
            return;
        };
        let in_flight = self.in_flight.take();
        self.runtime.spawn(async move {
            let _in_flight = in_flight;
            complete_partial_plan_items(&mut state).await;
        });
    }
}

impl PlanModeStreamState {
    fn queue_partial_completion(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let mut publications = Vec::new();
        for (_, mut item) in std::mem::take(&mut self.started_agent_message_items) {
            if let TurnItem::AgentMessage(message) = &mut item {
                message.phase = None;
                message.interruption =
                    Some("Stream interrupted before provider item finalization".to_string());
            }
            publications.push((None, item));
        }
        let plan_text = std::mem::take(&mut self.plan_item_state.streamed_text);
        publications.extend(self.plan_item_state.take_completion(plan_text, false));
        self.plan_item_state.queue_item_publications(publications)
    }

    async fn wait_for_publication(&self, publication: Option<tokio::task::JoinHandle<()>>) {
        if let Some(publication) = publication
            && let Err(error) = publication.await
        {
            tracing::warn!(turn_id = %self.plan_item_state.turn.sub_id, %error, "plan-mode item publication failed");
        }
    }
}

impl Drop for PlanModeStreamState {
    fn drop(&mut self) {
        // Drop detaches the publication task; the turn barrier lives in it.
        drop(self.queue_partial_completion());
    }
}

pub(super) async fn complete_partial_plan_items(state: &mut PlanModeStreamState) {
    let publication = state.queue_partial_completion();
    state.wait_for_publication(publication).await;
}

#[expect(
    clippy::expect_used,
    reason = "Owned state exists until its single handoff; a failed publication task cannot supply a replacement state"
)]
async fn handle_plan_segments(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    state: &mut PlanModeStreamState,
    item_id: &str,
    segments: Vec<ProposedPlanSegment>,
) {
    let starts_prose = !state.started_agent_message_items.contains_key(item_id)
        && segments.iter().any(|segment| {
            matches!(segment,
            ProposedPlanSegment::Normal(delta) if delta.chars().any(|ch| !ch.is_whitespace()))
        });
    let starts_plan = !state.plan_item_state.started
        && !state.plan_item_state.completed
        && segments.iter().any(|segment| {
            matches!(
                segment,
                ProposedPlanSegment::ProposedPlanStart | ProposedPlanSegment::ProposedPlanDelta(_)
            )
        });
    if !starts_prose && !starts_plan {
        handle_plan_segments_inner(sess, turn_context, state, item_id, segments).await;
        return;
    }
    sess.durable_history_commits_in_flight
        .fetch_add(1, Ordering::AcqRel);
    let mut owned = OwnedPlanStreamState {
        state: Some(std::mem::replace(
            state,
            PlanModeStreamState::new(sess, turn_context),
        )),
        in_flight: Some(crate::session::DurableHistoryCommitInFlight {
            session: Arc::clone(sess),
        }),
        runtime: tokio::runtime::Handle::current(),
    };
    let session = Arc::clone(sess);
    let turn = Arc::clone(turn_context);
    let item_id = item_id.to_string();
    let (send_state, receive_state) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        handle_plan_segments_inner(
            &session,
            &turn,
            owned.state.as_mut().expect("owned plan state"),
            &item_id,
            segments,
        )
        .await;
        // On an abandoned receiver, Drop closes the actual published prefix.
        let _ = send_state.send(owned);
    });
    let mut returned = receive_state
        .await
        .expect("owned plan publication task must return its state");
    *state = returned.state.take().expect("returned plan state");
}

/// Split the stream into normal assistant text vs. proposed plan content.
/// Normal text becomes AgentMessage deltas; plan content becomes PlanDelta +
/// TurnItem::Plan.
async fn handle_plan_segments_inner(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanModeStreamState,
    item_id: &str,
    segments: Vec<ProposedPlanSegment>,
) {
    for segment in segments {
        match segment {
            ProposedPlanSegment::Normal(delta) => {
                if delta.is_empty() {
                    continue;
                }
                let has_non_whitespace = delta.chars().any(|ch| !ch.is_whitespace());
                if !has_non_whitespace && !state.started_agent_message_items.contains_key(item_id) {
                    let entry = state
                        .leading_whitespace_by_item
                        .entry(item_id.to_string())
                        .or_default();
                    entry.push_str(&delta);
                    continue;
                }
                let delta = if !state.started_agent_message_items.contains_key(item_id) {
                    if let Some(prefix) = state.leading_whitespace_by_item.remove(item_id) {
                        format!("{prefix}{delta}")
                    } else {
                        delta
                    }
                } else {
                    delta
                };
                maybe_emit_pending_agent_message_start(sess, turn_context, state, item_id).await;

                let event = AgentMessageContentDeltaEvent {
                    thread_id: sess.thread_id.to_string(),
                    turn_id: turn_context.sub_id.clone(),
                    item_id: item_id.to_string(),
                    delta,
                };
                if let Some(item) = state.started_agent_message_items.get_mut(item_id) {
                    apply_partial_agent_message_delta(item, &event);
                }
                sess.send_event(turn_context, EventMsg::AgentMessageContentDelta(event))
                    .await;
            }
            ProposedPlanSegment::ProposedPlanStart => {
                if !state.plan_item_state.completed {
                    state.plan_item_state.start(sess, turn_context).await;
                }
            }
            ProposedPlanSegment::ProposedPlanDelta(delta) => {
                if !state.plan_item_state.completed {
                    if !state.plan_item_state.started {
                        state.plan_item_state.start(sess, turn_context).await;
                    }
                    state
                        .plan_item_state
                        .push_delta(sess, turn_context, item_id, &delta)
                        .await;
                }
            }
            // Only an explicitly closed block from the final message can complete the plan.
            ProposedPlanSegment::ProposedPlanEnd | ProposedPlanSegment::ProposedPlanUnterminated => {}
        }
    }
}

pub(super) fn append_partial_reasoning_text(parts: &mut Vec<String>, index: i64, delta: &str) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    if let Some(part) = parts.get_mut(index) {
        part.push_str(delta);
    } else if index == parts.len() {
        parts.push(delta.to_string());
    }
}

pub(super) fn apply_partial_agent_message_delta(item: &mut TurnItem, event: &AgentMessageContentDeltaEvent) {
    let TurnItem::AgentMessage(message) = item else {
        return;
    };
    if !event.delta.is_empty() {
        match message.content.last_mut() {
            Some(codex_protocol::items::AgentMessageContent::Text { text }) => {
                text.push_str(&event.delta);
            }
            None => message
                .content
                .push(codex_protocol::items::AgentMessageContent::Text {
                    text: event.delta.clone(),
                }),
        }
    }
}

pub(super) async fn emit_streamed_assistant_text_delta(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    plan_mode_state: Option<&mut PlanModeStreamState>,
    item_id: &str,
    parsed: ParsedAssistantTextDelta,
) -> Option<AgentMessageContentDeltaEvent> {
    if parsed.is_empty() {
        return None;
    }
    if let Some(state) = plan_mode_state {
        if !parsed.plan_segments.is_empty() {
            handle_plan_segments(sess, turn_context, state, item_id, parsed.plan_segments).await;
        }
        return None;
    }
    if parsed.visible_text.is_empty() {
        return None;
    }
    let event = AgentMessageContentDeltaEvent {
        thread_id: sess.thread_id.to_string(),
        turn_id: turn_context.sub_id.clone(),
        item_id: item_id.to_string(),
        delta: parsed.visible_text,
    };
    sess.send_event(
        turn_context,
        EventMsg::AgentMessageContentDelta(event.clone()),
    )
    .await;
    Some(event)
}

/// Flush buffered assistant text parser state when an assistant message item ends.
pub(super) async fn flush_assistant_text_segments_for_item(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    plan_mode_state: Option<&mut PlanModeStreamState>,
    parsers: &mut AssistantMessageStreamParsers,
    item_id: &str,
) {
    let parsed = parsers.finish_item(item_id);
    let _ =
        emit_streamed_assistant_text_delta(sess, turn_context, plan_mode_state, item_id, parsed)
            .await;
}

/// Flush any remaining buffered assistant text parser state at response completion.
pub(super) async fn flush_assistant_text_segments_all(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    mut plan_mode_state: Option<&mut PlanModeStreamState>,
    parsers: &mut AssistantMessageStreamParsers,
) -> Vec<AgentMessageContentDeltaEvent> {
    let mut emitted = Vec::new();
    for (item_id, parsed) in parsers.drain_finished() {
        if let Some(event) = emit_streamed_assistant_text_delta(
            sess,
            turn_context,
            plan_mode_state.as_deref_mut(),
            &item_id,
            parsed,
        )
        .await
        {
            emitted.push(event);
        }
    }
    emitted
}

/// Emit a completed agent message in plan mode, respecting deferred starts.
async fn emit_agent_message_in_plan_mode(
    agent_message: codex_protocol::items::AgentMessageItem,
    state: &mut PlanModeStreamState,
) {
    let agent_message_id = &agent_message.id;
    let started = state.started_agent_message_items.remove(agent_message_id);
    let publication = if agent_message_text(&agent_message).trim().is_empty() {
        state.pending_agent_message_items.remove(agent_message_id);
        started.and_then(|item| state.plan_item_state.queue_item_publications(vec![(None, item)]))
    } else {
        let start = started.is_none().then(|| {
            state
                .pending_agent_message_items
                .remove(agent_message_id)
                .unwrap_or_else(|| {
                    TurnItem::AgentMessage(codex_protocol::items::AgentMessageItem {
                        id: agent_message_id.clone(),
                        content: Vec::new(),
                        phase: None,
                        interruption: None,
                    })
                })
        });
        state.plan_item_state.queue_item_publications(vec![(
            start,
            TurnItem::AgentMessage(agent_message),
        )])
    };
    state.wait_for_publication(publication).await;
}

/// Emit completion for a plan-mode turn item, handling agent messages specially.
async fn emit_turn_item_in_plan_mode(
    sess: &Session,
    turn_context: &TurnContext,
    turn_item: TurnItem,
    previously_active_item: Option<&TurnItem>,
    state: &mut PlanModeStreamState,
) {
    match turn_item {
        TurnItem::AgentMessage(agent_message) => {
            emit_agent_message_in_plan_mode(agent_message, state).await;
        }
        _ => {
            if previously_active_item.is_none() {
                sess.emit_turn_item_started(turn_context, &turn_item).await;
            }
            sess.emit_turn_item_completed(turn_context, turn_item).await;
        }
    }
}

/// Handle a completed assistant response item in plan mode, returning true if handled.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_assistant_item_done_in_plan_mode(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_store: &codex_extension_api::ExtensionData,
    item: &ResponseItem,
    state: &mut PlanModeStreamState,
    previously_active_item: Option<&TurnItem>,
    last_agent_message: &mut Option<String>,
    assistant_output: &mut Option<FinalizedAssistantOutput>,
    final_message_candidate: &mut Option<codex_protocol::protocol::AcceptedFinalMessage>,
) -> std::io::Result<bool> {
    if let ResponseItem::Message { role, id, content, .. } = item
        && role == "assistant"
    {
        let text = content
            .iter()
            .filter_map(|entry| match entry {
                ContentItem::OutputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        let plan_text = extract_proposed_plan_text(&text);
        // Only an unfinished source item may leave a recoverable preview. If
        // its finalized message has no closed plan, drop the abandoned text
        // but still let cleanup close the live item (or a later plan fill it).
        if plan_text.is_none()
            && let Some(source_item_id) = state.plan_item_state.streamed_from_item_id.as_deref()
            && id.as_ref().map(|id| id.as_str()) == Some(source_item_id)
        {
            state.plan_item_state.streamed_text.clear();
            state.plan_item_state.streamed_from_item_id = None;
        }
        let finalized_turn_item = finalize_non_tool_response_item(
            sess,
            TurnItemContributorPolicy::Run(turn_store),
            item,
            /*plan_mode*/ true,
        )
        .await;
        let finalized_facts = finalized_turn_item.as_ref().map(|item| item.facts.clone());
        record_completed_response_item_with_finalized_facts(
            sess, turn_context, item, finalized_facts.as_ref(),
        ).await?;
        if let Some(text) = plan_text.as_ref() {
            state
                .plan_item_state
                .complete_with_text(text.clone(), /*start_if_missing*/ true)
                .await;
        }
        if let Some(finalized_turn_item) = finalized_turn_item {
            emit_turn_item_in_plan_mode(
                sess,
                turn_context,
                finalized_turn_item.turn_item,
                previously_active_item,
                state,
            )
            .await;
        }
        let final_last_agent_message = finalized_facts
            .as_ref()
            .and_then(|facts| facts.last_agent_message.clone());
        if let Some(candidate) = finalized_facts
            .as_ref()
            .and_then(|facts| facts.assistant_output.clone())
            .and_then(final_message_candidate_from_output)
        {
            update_final_message_candidate(final_message_candidate, candidate);
        } else if final_message_candidate.is_none()
            && let Some(text) = plan_text
        {
            *final_message_candidate = Some(codex_protocol::protocol::AcceptedFinalMessage {
                item_id: state.plan_item_state.item_id.clone(),
                text,
                origin: codex_protocol::protocol::AcceptedFinalMessageOrigin::Plan,
                completion_attempt_id: String::new(),
            });
        }

        if let Some(agent_message) = final_last_agent_message {
            *last_agent_message = Some(agent_message);
        }
        if let Some(output) = finalized_facts.and_then(|facts| facts.assistant_output) {
            *assistant_output = Some(output);
        }
        return Ok(true);
    }
    Ok(false)
}

