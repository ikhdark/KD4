use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;
use crate::FunctionCallError;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::RequiredToolTerminal;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::context::ToolDispatchSettlement;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use super::ToolCallRuntime;
use tokio::task::JoinError;
use tracing::warn;

#[derive(Debug)]
pub(crate) struct ToolCallCompletion {
    pub(crate) response: ResponseInputItem,
    pub(crate) required_terminal: Option<RequiredToolTerminal>,
    pub(crate) failure_detail: Option<ResponseItem>,
    /// This dispatch owns a settled result that can be relayed after a stream interruption.
    pub(crate) settled_for_interruption: bool,
    pub(crate) pending_continuation_ack: Option<crate::tools::code_mode::PendingContinuationAcknowledgment>,
}

impl ToolCallCompletion {
    pub(crate) fn nonterminal(response: ResponseInputItem) -> Self {
        Self {
            response,
            required_terminal: None,
            failure_detail: None,
            settled_for_interruption: false,
            pending_continuation_ack: None,
        }
    }
}

/// Use registry-owned settlement for this exact invocation, never the model-facing
/// response or a synthetic cancellation. A successful carrier is only the cell
/// observer's outcome; it does not attest to every nested execution or effect.
pub(super) fn settles_interrupted_tool_call(
    call: &ToolCall,
    settlement: Option<&ToolDispatchSettlement>,
    outcome: ToolOutputOutcome,
    nested_effects_settled: bool,
) -> bool {
    if outcome == ToolOutputOutcome::Yielded || !nested_effects_settled {
        return false;
    }
    let Some(settlement) = settlement.filter(|settlement| {
        settlement.operation_history(&call.call_id).is_some()
    }) else {
        return false;
    };
    match settlement.failure() {
        Some(failure) => {
            failure.live_operations.is_empty()
                && matches!(
                    (failure.execution_state, failure.effects),
                    (ToolExecutionState::NotStarted, ToolEffectsState::None)
                        | (ToolExecutionState::Completed, ToolEffectsState::None | ToolEffectsState::Reported)
                )
        }
        None => outcome == ToolOutputOutcome::Success,
    }
}

pub(super) fn required_tool_terminal(
    call: &ToolCall,
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminal> {
    let cause = required_tool_terminal_cause(outcome_context, signal)?;
    let label = match cause {
        RequiredToolTerminalCause::Blocked => "blocked",
        RequiredToolTerminalCause::Failure => "failed",
    };
    let message = format!("required tool `{}` {label}", call.tool_name);
    // A cell stopped by a nested tool names that tool and its reason. The cell's
    // own name would tell the recipient nothing about what actually blocked it.
    let message = match signal
        .and_then(|signal| signal.get("nested_terminal_reason"))
        .and_then(serde_json::Value::as_str)
    {
        Some(reason) => format!("{message}: {reason}"),
        None => message,
    };
    Some(RequiredToolTerminal {
        call_id: call.call_id.clone(),
        cause,
        message,
    })
}

pub(crate) fn required_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminalCause> {
    if outcome_context.outcome == ToolOutputOutcome::Yielded {
        return None;
    }
    let signalled = signal
        .and_then(|value| value.get("outcome"))
        .and_then(serde_json::Value::as_str);
    match signalled {
        Some("blocked") => Some(RequiredToolTerminalCause::Blocked),
        _ => match outcome_context.outcome {
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => None,
            ToolOutputOutcome::Skipped
                if outcome_context.skip_disposition
                    == Some(ToolOutputSkipDisposition::BlockingRequiredOperation) =>
            {
                Some(RequiredToolTerminalCause::Blocked)
            }
            ToolOutputOutcome::Success
            | ToolOutputOutcome::Yielded
            | ToolOutputOutcome::Skipped => None,
        },
    }
}

pub(crate) fn required_tool_error_terminal_cause(
    error: &FunctionCallError,
) -> Option<RequiredToolTerminalCause> {
    match error {
        // Refusal applies to this operation. Required-operation outcomes and
        // turn cancellation have their own explicit terminal paths.
        FunctionCallError::Structured(failure)
            if failure.code == codex_protocol::tool_failure::ToolFailureCode::RequiredOperationBlocked =>
        {
            Some(RequiredToolTerminalCause::Blocked)
        }
        FunctionCallError::Structured(_) | FunctionCallError::DeniedToModel(_)
        | FunctionCallError::RespondToModel(_) => None,
        FunctionCallError::RequiredOperationBlocked(_) => Some(RequiredToolTerminalCause::Blocked),
        FunctionCallError::Fatal(_) => Some(RequiredToolTerminalCause::Failure),
    }
}

fn reused_failure_diagnosis(
    tool_name: &codex_tools::ToolName,
    failure_fingerprint: &str,
) -> String {
    serde_json::json!({
        "kind": "reused_failure_diagnosis",
        "tool_name": tool_name.to_string(),
        "failure_fingerprint": failure_fingerprint,
        "executed": false,
        "outcome": "skipped",
        "retry_condition": "changed_action_or_relevant_state",
        "required_action": "change_route_or_state",
        "reason": "Execution was suppressed because this action previously produced the same failure fingerprint against the observed unchanged state. This is reused failure evidence, not a new execution or a determination that the underlying failure is permanent.",
        "next_action": "Do not repeat this call with unchanged arguments; change the action or relevant state before the next call.",
    })
    .to_string()
}

pub(super) fn reused_failure_completion(call: &ToolCall, failure_fingerprint: &str) -> ToolCallCompletion {
    let output = FunctionCallOutputPayload::from_text(reused_failure_diagnosis(
        &call.tool_name,
        failure_fingerprint,
    ));
    ToolCallCompletion::nonterminal(ResponseInputItem::FunctionCallOutput {
        call_id: call.call_id.clone(),
        output,
    })
}

pub(super) fn suppressed_function_response(call_id: &str, message: String) -> ResponseInputItem {
    let mut output = FunctionCallOutputPayload::from_text(message);
    output.success = Some(false);
    ResponseInputItem::FunctionCallOutput {
        call_id: call_id.to_string(),
        output,
    }
}

impl ToolCallRuntime {
    pub(super) async fn joined_tool_result(
        result: Result<Result<AnyToolResult, FunctionCallError>, JoinError>,
        dispatch_state: &ToolDispatchState,
    ) -> Result<AnyToolResult, FunctionCallError> {
        match result {
            Ok(result) => result,
            Err(error) => {
                let error = Self::tool_task_join_error(error);
                // A joined panic cannot execute the registry's terminal branch;
                // it must still obey the same completion/cancellation election.
                dispatch_state.try_complete();
                Err(error)
            }
        }
    }

    pub(super) fn tool_task_join_error(err: JoinError) -> FunctionCallError {
        FunctionCallError::Fatal(format!("tool task failed to receive: {err:?}"))
    }

    pub(crate) fn search_failure_detail(
        call: &ToolCall,
        error: &FunctionCallError,
    ) -> Option<ResponseItem> {
        if !matches!(call.payload, ToolPayload::ToolSearch { .. }) {
            return None;
        }
        Some(Self::search_failure_detail_for_call_id(
            &call.call_id,
            error,
        ))
    }

    pub(crate) fn search_failure_detail_for_call_id(
        call_id: &str,
        error: &FunctionCallError,
    ) -> ResponseItem {
        let (kind, message) = match error {
            FunctionCallError::Structured(failure) => ("failed", failure.message.as_str()),
            FunctionCallError::RespondToModel(message) => ("failed", message.as_str()),
            FunctionCallError::DeniedToModel(message)
            | FunctionCallError::RequiredOperationBlocked(message) => ("denied", message.as_str()),
            FunctionCallError::Fatal(_) => (
                "internal",
                "Tool search could not complete because of an internal failure.",
            ),
        };
        let end = message.floor_char_boundary(1_024.min(message.len()));
        let mut failure = error.failure();
        // Preserve discovery's bounded diagnostic and internal-error redaction
        // in the structured channel as well as in the legacy message field.
        failure.message = message[..end].to_string();
        // Reuse the untrusted contextual envelope so discovery diagnostics do
        // not become a new user turn in history projection or compaction.
        crate::context::ContextualUserFragment::into(
            crate::context::AdditionalContextUserFragment::new(
                "tool_search_failure".to_string(),
                serde_json::json!({
                "tool_search_failure": {"call_id":call_id,"kind":kind,"message":&message[..end],"truncated":end < message.len(),"tool_failure":failure}
                }).to_string(),
            ),
        )
    }

    pub(super) fn failure_response(call: ToolCall, err: FunctionCallError) -> ResponseInputItem {
        Self::failure_response_for_message(&call, err.model_message())
    }

    pub(crate) fn failure_response_for_message(
        call: &ToolCall,
        message: String,
    ) -> ResponseInputItem {
        match &call.payload {
            ToolPayload::ToolSearch { .. } => {
                warn!(target: "codex_core::tools::parallel", call_id = call.call_id, %message, "tool search failed");
                ResponseInputItem::ToolSearchOutput {
                    call_id: call.call_id.clone(),
                    status: "incomplete".to_string(),
                    execution: "client".to_string(),
                    tools: Vec::new(),
                    omitted_result_count: None,
                }
            }
            ToolPayload::Custom { .. } => ResponseInputItem::CustomToolCallOutput {
                call_id: call.call_id.clone(),
                name: None,
                output: codex_protocol::models::FunctionCallOutputPayload {
                    body: codex_protocol::models::FunctionCallOutputBody::Text(message),
                    success: Some(false),
                },
            },
            _ => ResponseInputItem::FunctionCallOutput {
                call_id: call.call_id.clone(),
                output: codex_protocol::models::FunctionCallOutputPayload {
                    body: codex_protocol::models::FunctionCallOutputBody::Text(message),
                    success: Some(false),
                },
            },
        }
    }

    pub(super) fn aborted_response(call: &ToolCall, secs: f32, invocation: &ToolInvocation) -> AnyToolResult {
        AnyToolResult {
            workspace_source_invalidated: false,
            call_id: call.call_id.clone(),
            payload: call.payload.clone(),
            operation_history: None,
            result: Box::new(AbortedToolOutput {
                message: Self::abort_message_for(invocation, call, secs),
                recovery: None,
            }),
            model_projection: None,
            source_dependencies: None,
            code_mode_feedback: Vec::new(),
            provider_read_offer_eligible: false,
        }
    }

    /// Renders a cancelled call from whatever origin recorded itself.
    ///
    /// The call's own cause wins over the turn's: a nested runtime deadline is
    /// more specific than the turn tearing down around it. Only a cancellation
    /// no origin recorded falls back to the historical user wording.
    pub(super) fn abort_message_for(invocation: &ToolInvocation, call: &ToolCall, secs: f32) -> String {
        let cause = invocation.source.cancellation_cause().or_else(|| {
            invocation
                .step_context
                .turn
                .cancellation_cause
                .get()
                .cloned()
        });
        match cause {
            Some(cause) => Self::abort_message_with_reason(call, secs, &cause.describe()),
            None => Self::abort_message(call, secs),
        }
    }

    fn abort_message(call: &ToolCall, secs: f32) -> String {
        Self::abort_message_with_reason(call, secs, "aborted by user")
    }

    fn abort_message_with_reason(call: &ToolCall, secs: f32, reason: &str) -> String {
        if call.tool_name == codex_tools::ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME) {
            format!("Wall time: {secs:.1} seconds\n{reason}")
        } else {
            format!("{reason} after {secs:.1}s")
        }
    }
}
