//! Owns the finish notification of the dispatch that wins the terminal election.

use std::time::Instant;

use codex_extension_api::ToolCallOutcome;

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::lifecycle::notify_tool_finish;
use super::phase_timing::LifecyclePhase;
use super::phase_timing::record_lifecycle_phase;
use std::sync::Arc;
use super::result::AnyToolResult;

pub(super) async fn finish_projected_tool(
    invocation: &ToolInvocation,
    dispatch_state: &ToolDispatchState,
    outcome: ToolCallOutcome,
) -> bool {
    // Required commits have settled. Claim completion before an observer
    // can yield to cancellation; only the winner notifies and records timing.
    if !dispatch_state.try_complete() {
        return false;
    }
    let phase_started = Instant::now();
    notify_tool_finish(invocation, outcome).await;
    record_lifecycle_phase(invocation, LifecyclePhase::NotifyFinish, phase_started);
    true
}

pub(super) async fn notify_tool_finish_if_unclaimed(
    invocation: &ToolInvocation,
    dispatch_state: &ToolDispatchState,
    error: &FunctionCallError,
    outcome: ToolCallOutcome,
) -> Result<bool, FunctionCallError> {
    if let Err(accounting) =
        crate::tools::lifecycle::notify_required_tool_finish(invocation, outcome).await
    {
        if dispatch_state.try_accounting_unconfirmed() {
            let error = FunctionCallError::RespondToModel(format!("{error}\n\n{accounting}"));
            notify_tool_finish(
                invocation,
                ToolCallOutcome::Failed {
                    handler_executed: dispatch_state.handler_started(),
                },
            )
            .await;
            return Err(error);
        }
        return Ok(false);
    }
    // Claim terminal ownership before an observer can yield to cancellation.
    if !dispatch_state.try_complete() {
        return Ok(false);
    }
    notify_tool_finish(invocation, outcome).await;
    Ok(true)
}

pub(super) async fn settle_terminal(
    invocation: ToolInvocation,
    dispatch_state: Arc<ToolDispatchState>,
    lifecycle_outcome: ToolCallOutcome,
    err: FunctionCallError,
) -> Result<AnyToolResult, FunctionCallError> {
    if let Err(accounting) = crate::tools::lifecycle::notify_required_tool_finish(
        &invocation,
        lifecycle_outcome,
    )
    .await
    {
        if dispatch_state.try_accounting_unconfirmed() {
            let error =
                FunctionCallError::RespondToModel(format!("{err}\n\n{accounting}"));
            notify_tool_finish(&invocation, lifecycle_outcome).await;
            return Err(error);
        }
        return Err(err);
    }
    if finish_projected_tool(&invocation, &dispatch_state, lifecycle_outcome).await
        || dispatch_state.is_aborted()
    {
        // The cancellation owner retains every handler's recovery information
        // and owns the single aborted lifecycle notification.
        Err(err)
    } else {
        Err(FunctionCallError::RespondToModel(
            "tool cancelled after runtime cleanup".to_string(),
        ))
    }
}
