//! Owns obtaining one provider checkpoint over the Responses stream.

use std::sync::Arc;
use std::time::Duration;

use codex_model_provider_info::STREAM_IDLE_TIMEOUT;
use codex_model_provider_info::STREAM_MAX_RETRIES;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::TokenUsage;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::Prompt;
use crate::ResponseStream;
use crate::client::ModelClientSession;
use crate::client_common::ResponseEvent;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_retry::AccountChangeWait;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_retryable_response_stream_error;
use crate::responses_retry::response_stream_failure;
use crate::responses_retry::wait_for_account_change;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::TurnTimingState;

// Compaction has a smaller safe recovery budget than sampling.
const MAX_REMOTE_COMPACTION_V2_STREAM_RETRIES: u64 = 2;

// The provider returns the checkpoint only when generation finishes, so the whole
// generation is silence to the progress deadline. Long tasks grow the summary; at
// about 14K tokens it needed ~300 s and the default 300 s deadline failed every attempt.
const REMOTE_COMPACTION_V2_PROGRESS_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub(super) fn remote_compaction_progress_timeout() -> Duration {
    STREAM_IDLE_TIMEOUT.max(REMOTE_COMPACTION_V2_PROGRESS_TIMEOUT)
}

pub(super) struct RemoteCompactionV2Output {
    pub(super) compaction_output: ResponseItem,
    pub(super) token_usage: Option<TokenUsage>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_remote_compaction_request_v2(
    sess: &Session,
    turn_context: &TurnContext,
    request_effort: Option<ReasoningEffortConfig>,
    client_session: &mut ModelClientSession,
    prompt: &Prompt,
    responses_metadata: &CodexResponsesMetadata,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<RemoteCompactionV2Output> {
    client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
    client_session.set_startup_timing(Arc::clone(&sess.startup_timing));
    let max_retries = STREAM_MAX_RETRIES.min(MAX_REMOTE_COMPACTION_V2_STREAM_RETRIES);
    let mut retry_state = ResponsesStreamRetryState::new(max_retries, recovery_wait);
    turn_context.turn_timing_state.begin_compaction_generation();
    // Reuse the wire effort paired with the prompt's positional updates, even
    // if a late selection arrives during preparation or a transport retry.
    loop {
        retry_state.check_retry_budget(cancellation_token)?;
        retry_state.begin_attempt(turn_context, ResponsesStreamRequest::RemoteCompactionV2);
        let model_request_timing_guard = turn_context.turn_timing_state.begin_model_request_wait();
        let service_tier =
            crate::session::turn::service_tier_for_sampling(sess, turn_context).await;
        let stream_result = tokio::select! {
            _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
            result = client_session.stream(
                prompt,
                &turn_context.model_info,
                &turn_context.session_telemetry,
                request_effort.clone(),
                codex_protocol::config_types::ReasoningSummary::None,
                service_tier,
                responses_metadata,
            ) => result,
        };
        drop(model_request_timing_guard);
        sess.bind_rate_limit_account(turn_context, client_session.dispatched_account().cloned())
            .await;
        if let Err(CodexErr::UsageLimitReached(error)) = &stream_result {
            sess.record_refusal_quota(turn_context, error, client_session.quota_context()).await;
        }
        let result = match stream_result {
            Ok(stream) => {
                collect_compaction_output(
                    stream,
                    Some(&turn_context.turn_timing_state),
                    Some((sess, turn_context)),
                    client_session.quota_context(),
                    &turn_context.model_info.slug,
                    cancellation_token,
                )
                .await
            }
            Err(err) => Err(err),
        };

        match result {
            Ok(compaction_output) => return Ok(compaction_output),
            // Refused before the provider accepted it: the reset or another account
            // makes the same request succeed, as for the requests of the turn.
            Err(CodexErr::UsageLimitReached(limit)) => {
                if !wait_for_account_change(
                    AccountChangeWait::UsageLimit(&limit, client_session.dispatched_account()),
                    &mut retry_state,
                    sess,
                    turn_context,
                    cancellation_token,
                )
                .await?
                {
                    return Err(CodexErr::UsageLimitReached(limit));
                }
                turn_context.turn_timing_state.record_model_retry();
            }
            Err(err) => {
                // The shared owner stops on an accepted or ambiguous dispatch
                // before a progress timeout can start a second compaction.
                handle_retryable_response_stream_error(
                    &mut retry_state,
                    max_retries,
                    err,
                    client_session,
                    sess,
                    turn_context,
                    ResponsesStreamRequest::RemoteCompactionV2,
                    cancellation_token,
                )
                .await?;
                turn_context.turn_timing_state.record_model_retry();
            }
        }
    }
}

pub(super) async fn collect_compaction_output(
    mut stream: ResponseStream,
    timing_state: Option<&Arc<TurnTimingState>>,
    accounting_context: Option<(&Session, &TurnContext)>,
    quota: &crate::client_common::QuotaContext,
    requested_model: &str,
    cancellation_token: &CancellationToken,
) -> CodexResult<RemoteCompactionV2Output> {
    let attempt_identity = stream.attempt_identity().cloned();
    let mut output_item_count = 0usize;
    let mut compaction_count = 0usize;
    let mut compaction_output = None;
    let mut model_mismatch = None;
    let mut response_started = false;
    loop {
        let model_stream_wait_timing_guard =
            timing_state.map(TurnTimingState::begin_model_stream_wait);
        let next_event = tokio::select! {
            _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            event = stream.next() => event,
        };
        drop(model_stream_wait_timing_guard);
        let Some(event) = next_event else {
            break;
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                if let Some(token_usage) = error.terminal_usage() {
                    if let Some(timing) = timing_state {
                        timing.record_generation_token_usage(token_usage.as_ref());
                    }
                    if let (Some((sess, turn)), Some(usage)) =
                        (accounting_context, token_usage.as_ref())
                    {
                        sess.record_compaction_token_usage(
                            turn,
                            Some(usage),
                            attempt_identity.as_ref(),
                        )
                        .await?;
                    }
                }
                let provider_error = match &error {
                    CodexErr::TerminalResponse { source, .. } => source.as_ref(),
                    other => other,
                };
                if let CodexErr::UsageLimitReached(limit) = provider_error {
                    if let Some((sess, turn)) = accounting_context {
                        sess.record_refusal_quota(turn, limit, quota).await;
                    } else if let (Some(timing), Some(snapshot)) = (timing_state, limit.rate_limits.as_deref()) {
                        timing.record_provider_quota_windows(snapshot, crate::client_common::QuotaSource::Refusal, quota);
                    }
                }
                let error = if error.is_overload_refusal() { error.into_response_error() } else { error };
                return Err(if response_started && matches!(error, CodexErr::UsageLimitReached(_)) {
                    // Accepted work can be billed, so it is not repeated after a reset.
                    response_stream_failure(error, /*may_have_dispatched*/ true)
                } else {
                    error
                });
            }
        };
        response_started |= event.confirms_request_acceptance();
        let _model_stream_processing_timing_guard =
            timing_state.and_then(|timing| timing.begin_model_stream_processing(&event));
        if let Some(timing) = timing_state {
            // Ignored compactor messages are not user-visible or actionable.
            if matches!(
                &event,
                ResponseEvent::OutputItemDone(ResponseItem::Compaction { .. })
                    | ResponseEvent::Completed { .. }
            ) {
                timing.record_response_event_milestones(&event);
            }
            if let ResponseEvent::Completed { token_usage, .. } = &event {
                timing.record_generation_token_usage(token_usage.as_ref());
            }
        }
        match event {
            ResponseEvent::OutputItemDone(item) => {
                output_item_count += 1;
                if let ResponseItem::Compaction { .. } = item {
                    compaction_count += 1;
                    if compaction_output.is_none() {
                        compaction_output = Some(item);
                    }
                }
            }
            ResponseEvent::ServerModel(model) if !model.eq_ignore_ascii_case(requested_model) => {
                model_mismatch = Some(model);
            }
            ResponseEvent::Completed { response_id, token_usage, .. } => {
                let terminal_error = |source| CodexErr::TerminalResponse {
                    source: Box::new(source),
                    response_id: Some(response_id.clone()),
                    token_usage: token_usage.clone(),
                };
                // Consumption belongs to the physical response, even when its
                // checkpoint is invalid and must never be installed.
                if let Some((sess, turn)) = accounting_context {
                    sess.record_compaction_token_usage(
                        turn,
                        token_usage.as_ref(),
                        attempt_identity.as_ref(),
                    )
                    .await
                    .map_err(terminal_error)?;
                }
                if let Some(model) = model_mismatch {
                    tracing::warn!(target: "codex_core::compact",
                        branch = "rejected_wrong_model", %requested_model, reported_model = %model,
                        "rejected checkpoint from unexpected model"
                    );
                    return Err(terminal_error(CodexErr::InvalidRequest(format!(
                        "Remote compaction requested {requested_model} but the provider reported {model}. Original history was retained."
                    ))));
                }
                let compaction_output = match (compaction_count, compaction_output) {
                    (0, _) => return Err(terminal_error(CodexErr::InvalidRequest(format!(
                        "Remote compaction is unavailable or unverified for {requested_model}: the provider completed without a native checkpoint. Original history was retained."
                    )))),
                    (1, Some(item @ ResponseItem::Compaction { .. })) => item,
                    _ => return Err(terminal_error(CodexErr::Fatal(format!(
                        "Remote compaction expected exactly one checkpoint, got {compaction_count} from {output_item_count} output items."
                    )))),
                };
                if matches!(&compaction_output, ResponseItem::Compaction { encrypted_content, .. }
                    if encrypted_content.trim().is_empty())
                {
                    return Err(terminal_error(CodexErr::Fatal(
                        "Remote compaction returned a blank checkpoint.".to_string(),
                    )));
                }
                return Ok(RemoteCompactionV2Output { compaction_output, token_usage });
            }
            ResponseEvent::RateLimits(snapshot, source) => {
                if let Some((sess, turn)) = accounting_context {
                    sess.update_rate_limits(turn, snapshot, source, quota).await;
                } else if let Some(timing) = timing_state {
                    timing.record_provider_quota_windows(&snapshot, source, quota);
                }
            }
            _ => {}
        }
    }

    Err(CodexErr::Stream(
        "Remote compaction stream closed before response.completed".to_string(),
        None,
    ))
}
