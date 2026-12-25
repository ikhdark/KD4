//! Owns waiting for a matching process event without consuming output.

use codex_async_utils::OrCancelExt;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::unified_exec::ProcessEventFilter;

use super::WriteStdinArgs;
use super::argument_refusal;
use super::outcome::stdin_failure;
use super::retained_receipt::durable_evidence_note;

const EVENT_FILTER_IS_OBSERVATION_ONLY: &str =
    "event_filter is observation-only; omit chars, terminate, close_stdin, wait_for_output, yield_time_ms and max_output_tokens";

/// When a subscription ends without its event.
pub(super) struct SubscriptionLimits<'a> {
    pub(super) max_timeout_ms: u64,
    pub(super) nested_deadline: Option<std::time::Instant>,
    pub(super) failure_bound: Option<tokio::time::Instant>,
    pub(super) turn_handoff: Option<&'a CancellationToken>,
    pub(super) cancellation: &'a CancellationToken,
}

pub(super) async fn subscribe_events(
    session: &Session,
    args: &WriteStdinArgs,
    filter: &ProcessEventFilter,
    limits: SubscriptionLimits<'_>,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if args.has_interaction_options() {
        return Err(argument_refusal(EVENT_FILTER_IS_OBSERVATION_ONLY));
    }
    filter.validate(limits.max_timeout_ms).map_err(|message| argument_refusal(&message))?;
    let incarnation = args.incarnation.ok_or_else(|| FunctionCallError::structured(ToolFailure::no_effects(
        ToolFailureCode::StaleInput,
        "event_filter requires the originating process incarnation",
    )))?;
    let mut durable_error = None;
    if session.services.unified_exec_manager.process_incarnation(args.session_id).await.is_none() {
        match session.retained_process_result(args.session_id, incarnation).await {
            Ok(Some(receipt)) => {
                let result = filter.retained_observation(args.session_id, incarnation, &receipt)
                    .map_err(FunctionCallError::RespondToModel)?;
                return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))));
            }
            Ok(None) => {}
            Err(cause) => durable_error = Some(cause),
        }
    }
    let result = session.services.unified_exec_manager
        .filtered_process_events(
            args.session_id,
            incarnation,
            filter,
            // Return a timeout result with its cursor before a nested
            // wrapper deadline drops the call.
            crate::unified_exec::nested_poll_bound(limits.nested_deadline),
            limits.turn_handoff,
        )
        .or_cancel(limits.cancellation).await
        ;
    let mut result = match result {
        Ok(result) => result.map(|(_, value)| value),
        Err(_) => return Err(stdin_failure(
            session, ToolFailureCode::Cancelled,
            "process event subscription cancelled and closed; process and normal output are unchanged".into(),
            args.session_id, incarnation, limits.failure_bound,
        ).await),
    }
        .map_err(|message| FunctionCallError::RespondToModel(match &durable_error {
            Some(cause) => format!("{message}; {}", durable_evidence_note(cause)),
            None => message,
        }))?;
    if let Some(cause) = durable_error {
        result["durable_evidence_error"] = cause.into();
    }
    Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))))
}
