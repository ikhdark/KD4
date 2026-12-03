use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use codex_prompts::IncompleteReviewStatus;
use codex_prompts::render_review_exit_incomplete;
use codex_prompts::render_review_exit_success;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::items::EnteredReviewModeItem;
use codex_protocol::items::ExitedReviewModeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ReviewCodeLocation;
use codex_protocol::protocol::ReviewFinding;
use codex_protocol::protocol::ReviewLineRange;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnAbortReason;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockedReviewResponse {
    status: String,
    reason: String,
    unreviewed_scope: Vec<String>,
    required_action: String,
}

enum ReviewOutcome {
    Completed(ReviewOutputEvent),
    Blocked(BlockedReviewResponse),
    Incomplete {
        status: IncompleteReviewStatus,
        reason: String,
        required_action: &'static str,
        emit_diagnostic: bool,
    },
}

impl ReviewOutcome {
    fn after_abort(reason: &TurnAbortReason, parent_abort: bool) -> Self {
        let (status, reason, required_action) = match reason {
            TurnAbortReason::Interrupted if parent_abort => (
                IncompleteReviewStatus::Cancelled,
                "The parent review turn received an interrupt request.",
                "Wait for a new request before restarting the review.",
            ),
            TurnAbortReason::Interrupted => (
                IncompleteReviewStatus::Interrupted,
                "The reviewer turn was interrupted before producing an accepted result.",
                "If review is still requested, use available evidence and resume or re-run the review.",
            ),
            TurnAbortReason::Replaced => (
                IncompleteReviewStatus::Interrupted,
                "Another turn replaced the review.",
                "Continuation requires a new review request.",
            ),
            TurnAbortReason::ReviewEnded => (
                IncompleteReviewStatus::Interrupted,
                "The review ended before producing an accepted result.",
                "If review is still requested, use available evidence and resume or re-run the review.",
            ),
            TurnAbortReason::BudgetLimited => (
                IncompleteReviewStatus::Interrupted,
                "The reviewer hit its execution budget.",
                "Resolve the budget limit before resuming the remaining review.",
            ),
            TurnAbortReason::InternalError => (
                IncompleteReviewStatus::Failed,
                "The review worker stopped because of an internal error.",
                "Check the reported worker error before resuming the review.",
            ),
            TurnAbortReason::ProcessLost => (
                IncompleteReviewStatus::Interrupted,
                "The review process was lost.",
                "Recover available evidence before resuming the review.",
            ),
            TurnAbortReason::SessionShutdown => (
                IncompleteReviewStatus::Interrupted,
                "The session shut down before the review produced an accepted result.",
                "If review is still requested, resume it after reopening the session.",
            ),
        };
        Self::Incomplete {
            status,
            reason: reason.to_owned(),
            required_action,
            emit_diagnostic: !parent_abort,
        }
    }
}

// Preserve observed text, not inferred coverage. Only commentary and
// unvalidated output are copied; delegate reasoning stays on its original path.
#[derive(Default)]
struct ReviewProgress {
    update: Option<String>,
    unvalidated_output: Option<String>,
}

impl ReviewProgress {
    fn record_message(&mut self, message: &codex_protocol::protocol::AgentMessageEvent) {
        if let Some(excerpt) = review_recovery_excerpt(&message.message) {
            if message.phase == Some(MessagePhase::Commentary) {
                self.update = Some(excerpt);
            } else {
                self.unvalidated_output = Some(excerpt);
            }
        }
    }

    fn append_to(self, message: &mut String) {
        // JSON quoting keeps excerpts separated from the host's reason and action.
        if self.update != self.unvalidated_output
            && let Some(update) = self.update
        {
            message.push_str(&format!(
                "\n\nLast reviewer update (unverified): {}",
                serde_json::Value::String(update)
            ));
        }
        if let Some(output) = self.unvalidated_output {
            message.push_str(&format!(
                "\n\nUnvalidated reviewer output (not a verdict): {}",
                serde_json::Value::String(output)
            ));
        }
    }
}

fn review_recovery_excerpt(text: &str) -> Option<String> {
    const MAX_BYTES: usize = 2048;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_BYTES {
        return Some(text.to_owned());
    }
    Some(format!(
        "{} … [excerpt truncated]",
        &text[..text.floor_char_boundary(MAX_BYTES)]
    ))
}

#[derive(Default)]
struct ReviewTaskState {
    outcome: Option<ReviewOutcome>,
    progress: ReviewProgress,
}

pub(crate) struct ReviewTask {
    entered_review_mode: EnteredReviewModeItem,
    source_scope: Option<codex_git_utils::ReviewSourceScope>,
    state: Mutex<ReviewTaskState>,
}

impl ReviewTask {
    pub(crate) fn new(entered_review_mode: EnteredReviewModeItem) -> Self {
        Self {
            entered_review_mode,
            source_scope: None,
            state: Mutex::default(),
        }
    }

    pub(crate) fn with_source_scope(mut self, scope: codex_git_utils::ReviewSourceScope) -> Self {
        self.source_scope = Some(scope);
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ReviewTaskState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            let delegate = start_review_conversation(
                session.clone(),
                ctx.clone(),
                user_input,
                cancellation_token.clone(),
            )
            .await;
            let outcome = match delegate {
                Ok(receiver) => {
                    let Some(outcome) = process_review_events(
                        &session,
                        &ctx,
                        receiver,
                        &self,
                        &cancellation_token,
                    )
                    .await
                    else {
                        return Ok(super::TurnTaskResult::default());
                    };
                    outcome
                }
                Err(err) => {
                    self.state().outcome = Some(ReviewOutcome::Incomplete {
                        status: if matches!(err, CodexErr::TurnAborted) {
                            IncompleteReviewStatus::Interrupted
                        } else {
                            IncompleteReviewStatus::Failed
                        },
                        reason: format!("The reviewer could not start: {err}"),
                        required_action: "If review is still requested, check the startup error before starting it again.",
                        emit_diagnostic: false, // The returned error owns terminal diagnostics.
                    });
                    return Err(err);
                }
            };
            drop(standalone_work_guard);
            let outcome = match (&self.source_scope, outcome) {
                (Some(scope), ReviewOutcome::Completed(review)) => {
                    let result = tokio::select! {
                        biased;
                        () = cancellation_token.cancelled() => return Ok(super::TurnTaskResult::default()),
                        result = scope.clone().validate_async(review) => result,
                    };
                    match result {
                        Ok(review) => ReviewOutcome::Completed(review),
                        Err(reason) => {
                            // Rejected findings are not reusable against the wrong source.
                            self.state().progress.unvalidated_output = None;
                            ReviewOutcome::Incomplete {
                                status: IncompleteReviewStatus::Failed,
                                reason: format!("Review source validation failed: {reason}"),
                                required_action: "Re-establish the requested source comparison and resolve the rejection before re-running /review.",
                                emit_diagnostic: true,
                            }
                        }
                    }
                }
                (_, outcome) => outcome,
            };
            self.state().outcome = Some(outcome);
            Ok(super::TurnTaskResult::default())
        })
    }

    fn finalize<'a>(
        &'a self,
        session: &'a Session,
        ctx: &'a TurnContext,
        abort_reason: Option<&'a TurnAbortReason>,
    ) -> Option<BoxFuture<'a, ()>> {
        Some(Box::pin(async move {
            let ReviewTaskState { outcome, mut progress } = std::mem::take(&mut *self.state());
            let outcome = if let Some(reason) = abort_reason {
                // An abort owns this review's exit. An unvalidated candidate may
                // be the withdrawn verdict, so preserve only commentary here.
                progress.unvalidated_output = None;
                ReviewOutcome::after_abort(reason, /*parent_abort*/ true)
            } else {
                outcome.unwrap_or_else(|| ReviewOutcome::Incomplete {
                    status: IncompleteReviewStatus::Interrupted,
                    reason: "The review stopped before producing an accepted result.".to_owned(),
                    required_action: "If review is still requested, use available evidence and resume or re-run the review.",
                    emit_diagnostic: true,
                })
            };
            exit_review_mode(
                session,
                ctx,
                outcome,
                progress,
                &self.entered_review_mode.user_facing_hint,
            )
            .await;
        }))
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

async fn process_review_events(
    session: &Session,
    ctx: &TurnContext,
    receiver: async_channel::Receiver<Event>,
    task: &ReviewTask,
    cancellation_token: &CancellationToken,
) -> Option<ReviewOutcome> {
    let mut prev_agent_message: Option<codex_protocol::protocol::AgentMessageEvent> = None;
    let mut mirrored_web_search_starts = HashSet::new();
    let mut mirrored_web_search_ends = HashSet::new();
    let mut mirrored_patch_apply_begins = HashSet::new();
    let mut mirrored_patch_apply_ends = HashSet::new();
    let mut pending_completion_mirrors = Vec::<(String, serde_json::Value)>::new();
    let mut forwarded_terminal_error = None;
    loop {
        let event = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => return None,
            result = receiver.recv() => match result {
                Ok(event) => event,
                Err(_) => break,
            },
        };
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
                {
                    let mut state = task.state();
                    // A preceding message was not the final result even for
                    // legacy delegates that do not label commentary.
                    if let Some(update) = prev_agent_message
                        .as_ref()
                        .and_then(|previous| review_recovery_excerpt(&previous.message))
                    {
                        state.progress.update = Some(update);
                    }
                    state.progress.record_message(&message);
                }
                if let Some(message) = prev_agent_message.take() {
                    let item = TurnItem::AgentMessage(codex_protocol::items::AgentMessageItem {
                        id: uuid::Uuid::now_v7().to_string(),
                        content: vec![codex_protocol::items::AgentMessageContent::Text {
                            text: message.message,
                        }],
                        phase: message.phase,
                        interruption: None,
                    });
                    session.emit_turn_item_started(ctx, &item).await;
                    session.emit_turn_item_completed(ctx, item).await;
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
                session.send_event(ctx, EventMsg::Error(error)).await;
            }
            EventMsg::TurnComplete(task_complete) => {
                let candidate = task_complete.last_agent_message.as_deref();
                if let Some(error) = task_complete.error {
                    if let Some(excerpt) = candidate.and_then(review_recovery_excerpt) {
                        task.state().progress.unvalidated_output = Some(excerpt);
                    }
                    let reason = error.message.clone();
                    // Keep forwarding the original, typed error once.
                    if forwarded_terminal_error.as_ref() != Some(&error) {
                        session.send_event(ctx, EventMsg::Error(error)).await;
                    }
                    return Some(review_failed(reason, /*emit_diagnostic*/ false));
                }
                let outcome = match candidate.map(parse_model_review_response) {
                    Some(ModelReviewResponse::Completed(output)) => ReviewOutcome::Completed(output),
                    Some(ModelReviewResponse::Blocked(output)) => {
                        task.state().progress.unvalidated_output = None;
                        ReviewOutcome::Blocked(output)
                    }
                    Some(ModelReviewResponse::Invalid) | None => {
                        if let Some(excerpt) = candidate.and_then(review_recovery_excerpt) {
                            task.state().progress.unvalidated_output = Some(excerpt);
                        }
                        let reason = if candidate.is_some_and(|text| !text.trim().is_empty()) {
                            "The reviewer returned text that did not match the review result schema."
                        } else {
                            "The reviewer did not return a structured result."
                        };
                        ReviewOutcome::Incomplete {
                            status: IncompleteReviewStatus::Invalid,
                            reason: reason.to_owned(),
                            required_action: "Check any retained excerpts against the requested source and obtain a valid result for the unresolved review.",
                            emit_diagnostic: true,
                        }
                    }
                };
                return Some(outcome);
            }
            EventMsg::TurnAborted(aborted) => {
                // A delegate interruption is not a parent/user cancellation.
                let outcome = forwarded_terminal_error.map_or_else(
                    || ReviewOutcome::after_abort(&aborted.reason, /*parent_abort*/ false),
                    |error| review_failed(error.message, /*emit_diagnostic*/ false),
                );
                return Some(outcome);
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
                    session.send_event(ctx, other).await;
                }
            }
        }
    }
    Some(match forwarded_terminal_error {
        Some(error) => review_failed(error.message, /*emit_diagnostic*/ false),
        None => ReviewOutcome::Incomplete {
            status: IncompleteReviewStatus::Interrupted,
            reason: "The reviewer event stream closed without a terminal result.".to_owned(),
            required_action: "Check for a reviewer disconnect or failure before resuming the remaining review.",
            emit_diagnostic: true,
        },
    })
}

fn review_failed(reason: String, emit_diagnostic: bool) -> ReviewOutcome {
    ReviewOutcome::Incomplete {
        status: IncompleteReviewStatus::Failed,
        reason,
        required_action: "Resolve the reported reviewer error before resuming the remaining review.",
        emit_diagnostic,
    }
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
        EventMsg::WebSearchBegin(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::WebSearchEnd(event) => {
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

/// Publish the single exit selected by the parent terminal owner. Only a
/// completed, source-validated review receives the protocol's verdict payload.
async fn exit_review_mode(
    session: &Session,
    ctx: &TurnContext,
    outcome: ReviewOutcome,
    progress: ReviewProgress,
    scope_hint: &str,
) {
    let (review_output, user_message, assistant_message, diagnostic) = match outcome {
        ReviewOutcome::Completed(out) => {
            let rendered = render_review_exit_success(
                "The review explanation and findings are in the following assistant message.",
            );
            let assistant_message = render_review_output_text(&out);
            (Some(out), rendered, assistant_message, None)
        }
        ReviewOutcome::Blocked(blocked) => {
            // Keep the existing exact field names and typed scope for recovery
            // and for clients that read the blocked diagnostic.
            let blocked = serde_json::json!({
                "status": blocked.status,
                "reason": blocked.reason,
                "unreviewed_scope": blocked.unreviewed_scope,
                "required_action": blocked.required_action,
            })
            .to_string();
            let mut message = format!("Review blocked; no completed verdict.\n{blocked}");
            progress.append_to(&mut message);
            (
                None,
                render_review_exit_incomplete(IncompleteReviewStatus::Blocked),
                message,
                Some(blocked),
            )
        }
        ReviewOutcome::Incomplete {
            status,
            reason,
            required_action,
            emit_diagnostic,
        } => {
            let mut message = format!(
                "{}; no completed verdict.\n\nReason: {reason}\nRemaining scope: not reported by the reviewer.\nNext action: {required_action}",
                status.summary(),
            );
            if let Some(scope_hint) = review_recovery_excerpt(scope_hint) {
                message.push_str(&format!("\nRequested review: {scope_hint}"));
            }
            progress.append_to(&mut message);
            (
                None,
                render_review_exit_incomplete(status),
                message,
                emit_diagnostic.then(|| format!("{reason} {required_action}")),
            )
        }
    };

    if let Some(message) = diagnostic {
        session
            .send_event(
                ctx,
                EventMsg::Error(ErrorEvent {
                    message,
                    codex_error_info: None,
                }),
            )
            .await;
    }

    if let Err(error) = session
        .record_conversation_items(
            ctx,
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
                ctx,
                EventMsg::Error(ErrorEvent {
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
    session.emit_turn_item_started(ctx, &item).await;
    session.emit_turn_item_completed(ctx, item).await;
    if let Err(error) = session
        .record_response_item_and_emit_turn_item(
            ctx,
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
                ctx,
                EventMsg::Error(ErrorEvent {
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

