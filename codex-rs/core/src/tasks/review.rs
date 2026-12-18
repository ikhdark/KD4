mod events;

use events::process_review_events;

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
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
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
    fn record_message(&mut self, text: &str, phase: Option<&MessagePhase>) {
        if let Some(excerpt) = review_recovery_excerpt(text) {
            if phase == Some(&MessagePhase::Commentary) {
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

