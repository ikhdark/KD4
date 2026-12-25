//! How a joined dispatch becomes a ToolCallCompletion, including the interruption-settlement proof.

use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_tools::ToolOutputOutcome;
use crate::FunctionCallError;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use crate::tools::context::ToolDispatchSettlement;
use crate::tools::context::ToolDispatchState;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use super::ToolCallRuntime;
use tokio::task::JoinError;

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

}
