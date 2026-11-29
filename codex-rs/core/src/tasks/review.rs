use std::collections::HashSet;
use std::sync::Arc;

use codex_prompts::render_review_exit_interrupted;
use codex_prompts::render_review_exit_success;
use codex_protocol::ResponseItemId;
use codex_protocol::items::EnteredReviewModeItem;
use codex_protocol::items::ExitedReviewModeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ReviewCodeLocation;
use codex_protocol::protocol::ReviewFinding;
use codex_protocol::protocol::ReviewLineRange;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::review_format::render_review_output_text;
use futures::future::BoxFuture;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::codex_delegate::run_codex_thread_one_shot;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use codex_protocol::user_input::UserInput;

use super::SessionTask;
use super::SessionTaskResult;

// Enforce the exact model-facing schema without tightening the public wire
// types used to deserialize previously saved reviews.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewOutputEvent")]
struct CompletedReviewResponse {
    #[serde(deserialize_with = "deserialize_review_findings")]
    findings: Vec<ReviewFinding>,
    overall_correctness: String,
    overall_explanation: String,
    overall_confidence_score: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewFinding")]
struct StrictReviewFinding {
    title: String,
    body: String,
    confidence_score: f32,
    priority: i32,
    #[serde(with = "StrictReviewLocation")]
    code_location: ReviewCodeLocation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewCodeLocation")]
struct StrictReviewLocation {
    absolute_file_path: std::path::PathBuf,
    #[serde(with = "StrictReviewLineRange")]
    line_range: ReviewLineRange,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewLineRange")]
struct StrictReviewLineRange {
    start: u32,
    end: u32,
}

fn deserialize_review_findings<'de, D>(deserializer: D) -> Result<Vec<ReviewFinding>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct ExactFinding(#[serde(with = "StrictReviewFinding")] ReviewFinding);

    Vec::<ExactFinding>::deserialize(deserializer)
        .map(|findings| findings.into_iter().map(|ExactFinding(finding)| finding).collect())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct BlockedReviewResponse {
    status: String,
    reason: String,
    unreviewed_scope: Vec<String>,
    required_action: String,
}

#[derive(Clone)]
pub(crate) struct ReviewTask {
    entered_review_mode: EnteredReviewModeItem,
    source_scope: Option<codex_git_utils::ReviewSourceScope>,
}

impl ReviewTask {
    pub(crate) fn new(entered_review_mode: EnteredReviewModeItem) -> Self {
        Self {
            entered_review_mode,
            source_scope: None,
        }
    }

    pub(crate) fn with_source_scope(mut self, scope: codex_git_utils::ReviewSourceScope) -> Self {
        self.source_scope = Some(scope);
        self
    }
}

impl SessionTask for ReviewTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Review
    }

    fn span_name(&self) -> &'static str {
        "session_task.review"
    }

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(async move {
            let sess = Arc::clone(&session);
            let start_event = EventMsg::TurnStarted(TurnStartedEvent {
                turn_id: ctx.sub_id.clone(),
                trace_id: ctx.trace_id.clone(),
                started_at: ctx.turn_timing_state.started_at_unix_secs().await,
                model_context_window: ctx.model_context_window(),
                collaboration_mode_kind: ctx.collaboration_mode.mode,
            });
            sess.send_event(ctx.as_ref(), start_event).await;

            let item = TurnItem::EnteredReviewMode(self.entered_review_mode.clone());
            sess.emit_turn_item_started(ctx.as_ref(), &item).await;
            sess.emit_turn_item_completed(ctx.as_ref(), item).await;

            session
                .services
                .session_telemetry
                .counter("codex.task.review", /*inc*/ 1, &[]);

            let mut user_input = Vec::new();
            for item in input {
                match item {
                    TurnInput::UserInput { mut content, .. } => user_input.append(&mut content),
                    TurnInput::ResponseItem(_)
                    | TurnInput::AdditionalContext { .. }
                    | TurnInput::InternalResponseItem(_)
                    | TurnInput::InterAgentCommunication(_) => {}
                }
            }

            // Start sub-codex conversation and get the receiver for events.
            let standalone_work_guard = ctx.turn_timing_state.begin_standalone_work();
            let mut output = match start_review_conversation(
                session.clone(),
                ctx.clone(),
                user_input,
                cancellation_token.clone(),
            )
            .await
            {
                Ok(receiver) => process_review_events(session.clone(), ctx.clone(), receiver).await,
                Err(err) => {
                    if !cancellation_token.is_cancelled() {
                        let item = TurnItem::ExitedReviewMode(ExitedReviewModeItem {
                            id: uuid::Uuid::now_v7().to_string(),
                            review_output: None,
                        });
                        session.emit_turn_item_started(ctx.as_ref(), &item).await;
                        session.emit_turn_item_completed(ctx.as_ref(), item).await;
                    }
                    return Err(err);
                }
            };
            drop(standalone_work_guard);
            if let Some(scope) = self.source_scope.clone()
                && let Some(review) = output.take()
            {
                let result = tokio::select! {
                    biased;
                    () = cancellation_token.cancelled() => return Ok(super::TurnTaskResult::default()),
                    result = scope.validate_async(review) => result,
                };
                if cancellation_token.is_cancelled() {
                    return Ok(super::TurnTaskResult::default());
                }
                match result {
                    Ok(review) => output = Some(review),
                    Err(reason) => {
                        reject_review_source_validation(&session, &ctx, &reason, &cancellation_token)
                            .await;
                    }
                }
            }
            if !cancellation_token.is_cancelled() {
                exit_review_mode(Arc::clone(&session), output, ctx.clone()).await;
            }
            Ok(super::TurnTaskResult::default())
        })
    }

    fn abort<'a>(&'a self, session: Arc<Session>, ctx: Arc<TurnContext>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            exit_review_mode(session, /*review_output*/ None, ctx).await;
        })
    }
}

async fn start_review_conversation(
    session: Arc<Session>,
    ctx: Arc<TurnContext>,
    input: Vec<UserInput>,
    cancellation_token: CancellationToken,
) -> codex_protocol::error::Result<async_channel::Receiver<Event>> {
    let config = ctx.config.clone();
    let mut sub_agent_config = config.as_ref().clone();
    // Set explicit review rubric for the sub-agent
    sub_agent_config.base_instructions = Some(codex_prompts::review_base_instructions());

    let model = config
        .review_model
        .clone()
        .unwrap_or_else(|| ctx.model_info.slug.clone());
    sub_agent_config.model = Some(model);
    run_codex_thread_one_shot(
        sub_agent_config,
        Arc::clone(&session.services.auth_manager),
        Arc::clone(&session.services.models_manager),
        input,
        Arc::clone(&session),
        ctx.clone(),
        cancellation_token,
        SubAgentSource::Review,
        /*final_output_json_schema*/ None,
        /*initial_history*/ None,
    )
    .await
    .map(|io| io.rx_event)
}

async fn reject_review_source_validation(
    session: &Session,
    ctx: &TurnContext,
    reason: &str,
    cancellation_token: &CancellationToken,
) {
    if cancellation_token.is_cancelled() {
        return;
    }
    let message = format!("Review source validation failed: {reason}");
    // Error events are UI-only on replay. Retain this host rejection as
    // non-verdict history so a resumed review knows why no result was accepted.
    let item = ResponseItem::Message {
        id: Some(ResponseItemId::new("review-source-rejected")),
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: format!(
                "Review source validation rejected the result; no completed verdict.\n{message}\nRe-establish the requested source comparison and resolve the rejection before re-running /review."
            ),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    if let Err(error) = session.record_conversation_items(ctx, &[item]).await
        && !cancellation_token.is_cancelled()
    {
        session
            .send_event(
                ctx,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message: format!("Could not retain review source rejection: {error}"),
                    codex_error_info: None,
                }),
            )
            .await;
    }
    if !cancellation_token.is_cancelled() {
        session
            .send_event(
                ctx,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message,
                    codex_error_info: None,
                }),
            )
            .await;
    }
}

async fn process_review_events(
    session: Arc<Session>,
    ctx: Arc<TurnContext>,
    receiver: async_channel::Receiver<Event>,
) -> Option<ReviewOutputEvent> {
    let mut prev_agent_message: Option<codex_protocol::protocol::AgentMessageEvent> = None;
    let mut mirrored_web_search_starts = HashSet::new();
    let mut mirrored_web_search_ends = HashSet::new();
    let mut mirrored_patch_apply_begins = HashSet::new();
    let mut mirrored_patch_apply_ends = HashSet::new();
    let mut pending_completion_mirrors = Vec::<(String, serde_json::Value)>::new();
    let mut forwarded_terminal_error = None;
    while let Ok(event) = receiver.recv().await {
        if is_review_completion_mirror(&event.msg)
            && let Ok(payload) = serde_json::to_value(&event.msg)
            && let Some(index) = pending_completion_mirrors
                .iter()
                .position(|(turn, expected)| *turn == event.id && *expected == payload)
        {
            pending_completion_mirrors.swap_remove(index);
            continue;
        }
        match event.msg {
            EventMsg::AgentMessage(message) => {
                if let Some(message) = prev_agent_message.take() {
                    let item = TurnItem::AgentMessage(codex_protocol::items::AgentMessageItem {
                        id: uuid::Uuid::now_v7().to_string(),
                        content: vec![codex_protocol::items::AgentMessageContent::Text {
                            text: message.message,
                        }],
                        phase: message.phase,
                        interruption: None,
                    });
                    session.emit_turn_item_started(&ctx, &item).await;
                    session.emit_turn_item_completed(&ctx, item).await;
                }
                prev_agent_message = Some(message);
            }
            // Suppress the entire hidden assistant lifecycle: forwarding it
            // would trigger legacy AgentMessage via as_legacy_events(), which this
            // review flow intentionally hides in favor of structured output.
            EventMsg::ItemStarted(codex_protocol::protocol::ItemStartedEvent {
                item: TurnItem::AgentMessage(_),
                ..
            })
            | EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::AgentMessage(_),
                ..
            })
            | EventMsg::AgentMessageContentDelta(AgentMessageContentDeltaEvent { .. }) => {}
            // The parent review task owns the visible turn lifecycle. Forwarding the
            // delegate's start would expose two `TurnStarted` events for one review turn.
            EventMsg::TurnStarted(_) => {}
            // The reviewer's OwnTask ledger is not a parent plan update. In
            // particular, persisting it here would replace parent scope on resume.
            EventMsg::PlanUpdate(_) => {}
            EventMsg::Error(error) => {
                if error.affects_turn_status() {
                    forwarded_terminal_error = Some(error.clone());
                }
                session
                    .send_event(ctx.as_ref(), EventMsg::Error(error))
                    .await;
            }
            EventMsg::TurnComplete(task_complete) => {
                if let Some(error) = task_complete.error {
                    // The delegate terminal can carry the exact fatal error
                    // already dispatched live. Terminal-only errors still surface.
                    if forwarded_terminal_error.as_ref() != Some(&error) {
                        session
                            .send_event(ctx.as_ref(), EventMsg::Error(error))
                            .await;
                    }
                    return None;
                }
                let blocked = match task_complete
                    .last_agent_message
                    .as_deref()
                    .map(parse_model_review_response)
                {
                    Some(ModelReviewResponse::Completed(output)) => return Some(output),
                    Some(ModelReviewResponse::Blocked(output)) => {
                        serde_json::to_string(&output).ok()
                    }
                    Some(ModelReviewResponse::Invalid) | None => None,
                };
                // A blocked result retains machine-readable recovery context;
                // neither blocked nor invalid results are a completed verdict.
                if let Some(blocked) = &blocked {
                    // Error events reach the UI but are not replayed as model
                    // input. Retain the exact recovery scope for follow-up and
                    // resume without inventing a completed review verdict.
                    let item = ResponseItem::Message {
                        id: Some(ResponseItemId::new("review-blocked")),
                        role: "assistant".to_string(),
                        content: vec![ContentItem::OutputText {
                            text: format!("Review blocked; no completed verdict.\n{blocked}"),
                        }],
                        phase: None,
                        internal_chat_message_metadata_passthrough: None,
                    };
                    if let Err(error) = session.record_conversation_items(&ctx, &[item]).await {
                        session
                            .send_event(
                                ctx.as_ref(),
                                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                                    message: format!(
                                        "Could not retain blocked-review recovery context: {error}"
                                    ),
                                    codex_error_info: None,
                                }),
                            )
                            .await;
                    }
                }
                let message = blocked.unwrap_or_else(|| {
                    "Review did not return a valid structured result. Re-run /review; this is not a clean review verdict.".to_string()
                });
                session
                    .send_event(
                        ctx.as_ref(),
                        EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                            message,
                            codex_error_info: None,
                        }),
                    )
                    .await;
                return None;
            }
            EventMsg::TurnAborted(_) => {
                // Cancellation or abort: consumer will finalize with None.
                return None;
            }
            // Parent dispatch generates a legacy mirror from each canonical
            // item. Do not also forward the delegate's pre-namespace mirror.
            // If no canonical item reached us, keep the standalone legacy event.
            EventMsg::WebSearchBegin(event)
                if mirrored_web_search_starts.remove(&event.call_id) => {}
            EventMsg::WebSearchEnd(event)
                if mirrored_web_search_ends.remove(&event.call_id) => {}
            EventMsg::PatchApplyBegin(event)
                if mirrored_patch_apply_begins.remove(&event.call_id) => {}
            EventMsg::PatchApplyEnd(event)
                if mirrored_patch_apply_ends.remove(&event.call_id) => {}
            mut other => {
                match &other {
                    EventMsg::ItemStarted(event) => match &event.item {
                        TurnItem::WebSearch(item) => {
                            mirrored_web_search_starts.insert(item.id.clone());
                        }
                        TurnItem::FileChange(item) => {
                            mirrored_patch_apply_begins.insert(item.id.clone());
                        }
                        _ => {}
                    },
                    EventMsg::ItemCompleted(completed) => match &completed.item {
                        TurnItem::Reasoning(_) | TurnItem::UserMessage(_) | TurnItem::ImageView(_) => {
                            // Compare the full delegate projection before reparenting.
                            // Each generated parent copy consumes at most one identical
                            // delegate mirror; unmatched legacy-only events stay visible.
                            pending_completion_mirrors.extend(
                                completed.item
                                    .as_legacy_events(session.services.show_raw_agent_reasoning)
                                    .into_iter()
                                    .filter_map(|mirror| serde_json::to_value(mirror).ok())
                                    .map(|payload| (event.id.clone(), payload)),
                            );
                        }
                        TurnItem::WebSearch(item) => {
                            mirrored_web_search_ends.insert(item.id.clone());
                        }
                        TurnItem::FileChange(item) if item.status.is_some() => {
                            mirrored_patch_apply_ends.insert(item.id.clone());
                        }
                        _ => {}
                    },
                    _ => {}
                }
                reparent_review_event(&mut other, session.thread_id, &ctx.sub_id);
                if matches!(
                    &other,
                    EventMsg::ItemCompleted(ItemCompletedEvent {
                        item: TurnItem::ContextCompaction(_),
                        ..
                    })
                ) {
                    // A completed item closes the attempt even on failure. Only
                    // the delegate knows whether to emit the legacy success marker.
                    session
                        .send_event_raw(Event {
                            id: ctx.sub_id.clone(),
                            msg: other,
                        })
                        .await;
                } else {
                    session.send_event(ctx.as_ref(), other).await;
                }
            }
        }
    }
    // Channel closed without TurnComplete: treat as interrupted.
    None
}

fn is_review_completion_mirror(event: &EventMsg) -> bool {
    matches!(
        event,
        EventMsg::AgentReasoning(_)
            | EventMsg::AgentReasoningRawContent(_)
            | EventMsg::UserMessage(_)
            | EventMsg::ViewImageToolCall(_)
    )
}

// The parent owns the only announced lifecycle. Namespace provider IDs and
// normalize every surfaced payload owner to that parent lifecycle.
fn reparent_review_event(event: &mut EventMsg, thread_id: codex_protocol::ThreadId, turn_id: &str) {
    match event {
        EventMsg::ItemStarted(event) => {
            event.thread_id = thread_id;
            event.turn_id = turn_id.to_string();
            namespace_review_item(&mut event.item, turn_id);
        }
        EventMsg::ItemCompleted(event) => {
            event.thread_id = thread_id;
            event.turn_id = turn_id.to_string();
            namespace_review_item(&mut event.item, turn_id);
        }
        EventMsg::ReasoningContentDelta(event) => {
            event.thread_id = thread_id.to_string();
            event.turn_id = turn_id.to_string();
            event.item_id = format!("review-{turn_id}:{}", event.item_id);
        }
        EventMsg::ReasoningRawContentDelta(event) => {
            event.thread_id = thread_id.to_string();
            event.turn_id = turn_id.to_string();
            event.item_id = format!("review-{turn_id}:{}", event.item_id);
        }
        EventMsg::PlanDelta(event) => {
            event.thread_id = thread_id.to_string();
            event.turn_id = turn_id.to_string();
            event.item_id = format!("review-{turn_id}:{}", event.item_id);
        }
        EventMsg::AgentReasoningSectionBreak(event) => {
            event.item_id = format!("review-{turn_id}:{}", event.item_id)
        }
        EventMsg::ExecCommandBegin(event) => {
            event.turn_id = turn_id.to_string();
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::ExecCommandEnd(event) => {
            event.turn_id = turn_id.to_string();
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::ExecCommandOutputDelta(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::TerminalInteraction(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::McpToolCallBegin(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::McpToolCallProgress(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::McpToolCallEnd(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::DynamicToolCallResponse(event) => {
            event.turn_id = turn_id.to_string();
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::PatchApplyBegin(event) => {
            event.turn_id = turn_id.to_string();
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::PatchApplyUpdated(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::PatchApplyEnd(event) => {
            event.turn_id = turn_id.to_string();
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::TurnPhaseChanged(event) => event.turn_id = turn_id.to_string(),
        _ => {}
    }
}

fn namespace_review_item(item: &mut TurnItem, turn_id: &str) {
    macro_rules! namespace {
        ($item:ident) => {
            $item.id = format!("review-{turn_id}:{}", $item.id)
        };
    }
    match item {
        TurnItem::UserMessage(item) => namespace!(item),
        TurnItem::HookPrompt(item) => namespace!(item),
        TurnItem::AgentMessage(item) => namespace!(item),
        TurnItem::Plan(item) => namespace!(item),
        TurnItem::Reasoning(item) => namespace!(item),
        TurnItem::CommandExecution(item) => {
            namespace!(item);
            if let Some(parent) = &mut item.parent_call_id {
                *parent = format!("review-{turn_id}:{parent}");
            }
        }
        TurnItem::DynamicToolCall(item) => namespace!(item),
        TurnItem::CollabAgentToolCall(item) => namespace!(item),
        TurnItem::SubAgentActivity(item) => namespace!(item),
        TurnItem::WebSearch(item) => namespace!(item),
        TurnItem::ImageView(item) => namespace!(item),
        TurnItem::Sleep(item) => namespace!(item),
        TurnItem::ImageGeneration(item) => namespace!(item),
        TurnItem::EnteredReviewMode(item) => namespace!(item),
        TurnItem::ExitedReviewMode(item) => namespace!(item),
        TurnItem::FileChange(item) => namespace!(item),
        TurnItem::McpToolCall(item) => namespace!(item),
        TurnItem::ContextCompaction(item) => namespace!(item),
        // Extension-owned IDs are already host-generated, not provider item IDs.
        TurnItem::Extension(_) => {}
    }
}

fn review_output_json(text: &str) -> Option<&str> {
    let text = text.trim();
    let json = if let Some(fenced) = text.strip_prefix("```") {
        let (language, body) = fenced.split_once('\n')?;
        if !matches!(language.trim(), "" | "json") {
            return None;
        }
        body.strip_suffix("```")?.trim()
    } else {
        text
    };
    json.starts_with('{').then_some(json)
}

enum ModelReviewResponse {
    Completed(ReviewOutputEvent),
    Blocked(BlockedReviewResponse),
    Invalid,
}

/// Accept one complete JSON object, optionally enclosed in one Markdown fence.
/// Keep saved review wire types unchanged; validate new output at this boundary.
fn parse_model_review_response(text: &str) -> ModelReviewResponse {
    let Some(json) = review_output_json(text) else {
        return ModelReviewResponse::Invalid;
    };
    let Ok(shape) = serde_json::from_str::<serde_json::Value>(json) else {
        return ModelReviewResponse::Invalid;
    };
    // Only the blocked shape has a discriminator. An explicit null, unknown
    // status or mixed object must not fall through to a completed verdict.
    if shape.get("status").is_some() {
        return parse_blocked_review_response(json)
            .map_or(ModelReviewResponse::Invalid, ModelReviewResponse::Blocked);
    }
    parse_completed_review_response(json, &shape)
        .map_or(ModelReviewResponse::Invalid, ModelReviewResponse::Completed)
}

fn parse_completed_review_response(
    json: &str,
    shape: &serde_json::Value,
) -> Option<ReviewOutputEvent> {
    // Ordinary Serde structs can also deserialize positional JSON arrays.
    // Require objects in every location the review response declares as an object.
    if shape.get("findings")?.as_array()?.iter().any(|finding| {
        !finding.is_object()
            || !finding
                .get("code_location")
                .is_some_and(serde_json::Value::is_object)
            || !finding
                .pointer("/code_location/line_range")
                .is_some_and(serde_json::Value::is_object)
    }) {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_str(json);
    let mut output = CompletedReviewResponse::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    if !matches!(
        output.overall_correctness.as_str(),
        "patch is correct" | "patch is incorrect"
    ) || !(0.0..=1.0).contains(&output.overall_confidence_score)
        || output.overall_explanation.trim().is_empty()
        || (!output.findings.is_empty() && output.overall_correctness == "patch is correct")
        || !output.findings.iter().all(|finding| {
            (0.0..=1.0).contains(&finding.confidence_score)
                && (0..=3).contains(&finding.priority)
                && !finding.title.trim().is_empty()
                && !finding.body.trim().is_empty()
                && finding.code_location.absolute_file_path.is_absolute()
                && finding.code_location.line_range.start > 0
                && finding.code_location.line_range.end >= finding.code_location.line_range.start
        })
    {
        return None;
    }
    for finding in &mut output.findings {
        finding.title =
            codex_protocol::review_format::canonical_review_title(&finding.title, finding.priority);
        if finding.title.trim().len() <= 4 {
            return None;
        }
    }
    let mut seen = HashSet::new();
    output.findings.retain(|finding| {
        seen.insert((
            finding.title.clone(),
            finding.body.clone(),
            finding.confidence_score.to_bits(),
            finding.priority,
            finding.code_location.absolute_file_path.clone(),
            finding.code_location.line_range.start,
            finding.code_location.line_range.end,
        ))
    });
    Some(output)
}

fn parse_blocked_review_response(json: &str) -> Option<BlockedReviewResponse> {
    let output: BlockedReviewResponse = serde_json::from_str(json).ok()?;
    (output.status == "blocked"
        && !output.reason.trim().is_empty()
        && !output.unreviewed_scope.is_empty()
        && output
            .unreviewed_scope
            .iter()
            .all(|scope| !scope.trim().is_empty())
        && !output.required_action.trim().is_empty())
    .then_some(output)
}

/// Emits ExitedReviewMode item lifecycle with optional ReviewOutput,
/// and records the review output back into conversation history.
pub(crate) async fn exit_review_mode(
    session: Arc<Session>,
    review_output: Option<ReviewOutputEvent>,
    ctx: Arc<TurnContext>,
) {
    let (user_message, assistant_message) = if let Some(out) = review_output.as_ref() {
        let rendered = render_review_exit_success(
            "The review explanation and findings are in the following assistant message.",
        );
        let assistant_message = render_review_output_text(out);
        (rendered, assistant_message)
    } else {
        let rendered = render_review_exit_interrupted();
        let assistant_message =
            "The review produced no result (blocked, interrupted, failed, or invalid output). Resolve any reported blocker before re-running /review."
                .to_string();
        (rendered, assistant_message)
    };

    if let Err(error) = session
        .record_conversation_items(
            &ctx,
            &[ResponseItem::Message {
                id: Some(ResponseItemId::new("msg")),
                role: "user".to_string(),
                content: vec![ContentItem::InputText { text: user_message }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
        )
        .await
    {
        session
            .send_event(
                &ctx,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message: format!("Could not record review output: {error}"),
                    codex_error_info: None,
                }),
            )
            .await;
        return;
    }

    let exit_id = format!("review-exit:{}", uuid::Uuid::now_v7());
    let mirror_id = ResponseItemId::with_suffix("review-result", &exit_id);
    let item = TurnItem::ExitedReviewMode(ExitedReviewModeItem {
        id: exit_id,
        review_output,
    });
    session.emit_turn_item_started(ctx.as_ref(), &item).await;
    session.emit_turn_item_completed(ctx.as_ref(), item).await;
    if let Err(error) = session
        .record_response_item_and_emit_turn_item(
            ctx.as_ref(),
            ResponseItem::Message {
                id: Some(mirror_id),
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText {
                    text: assistant_message,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
        )
        .await
    {
        session
            .send_event(
                &ctx,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message: format!("Could not record review assistant output: {error}"),
                    codex_error_info: None,
                }),
            )
            .await;
    }

    // Review turns can run before any regular user turn, so explicitly
    // materialize rollout persistence. Do this after emitting review output so
    // file creation + git metadata collection cannot delay client-facing items.
    session.ensure_rollout_materialized().await;
}

