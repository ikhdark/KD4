//! Owns the finish notification of the dispatch that wins the terminal election.

use std::time::Instant;

use codex_extension_api::ToolCallOutcome;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolOutputOutcome;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::lifecycle::notify_tool_finish;
use super::feedback::PostToolUseFeedbackOutput;
use super::phase_timing::LifecyclePhase;
use super::phase_timing::record_lifecycle_phase;
use std::sync::Arc;
use super::result::AnyToolResult;

pub(super) fn lifecycle_outcome(result: &Result<AnyToolResult, FunctionCallError>) -> ToolCallOutcome {
    // A PostToolUse block rejects the result, not the already-completed tool execution.
    match result {
        Ok(result) => match result.outcome_for_logging() {
            ToolOutputOutcome::Skipped => ToolCallOutcome::Skipped,
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => {
                ToolCallOutcome::Completed { success: true }
            }
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => {
                ToolCallOutcome::Completed { success: false }
            }
        },
        Err(_) => ToolCallOutcome::Failed {
            handler_executed: true,
        },
    }
}

async fn finish_projected_tool(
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

pub(super) async fn settle_completed(
    invocation: &ToolInvocation,
    dispatch_state: &ToolDispatchState,
    lifecycle_outcome: ToolCallOutcome,
    mut result: AnyToolResult,
) -> AnyToolResult {
    if let Err(error) = crate::tools::lifecycle::notify_required_tool_finish(
        invocation,
        lifecycle_outcome,
    )
    .await
    {
        if dispatch_state.try_accounting_unconfirmed() {
            let message = error.to_string();
            result
                .code_mode_feedback
                .push(FunctionCallOutputContentItem::InputText {
                    text: message.clone(),
                });
            result.result = Box::new(PostToolUseFeedbackOutput {
                original: result.result,
                model_visible: FunctionToolOutput::from_text(
                    message.clone(),
                    Some(false),
                ),
                context_error: None,
                accounting_error: Some(message),
            });
            notify_tool_finish(
                invocation,
                ToolCallOutcome::Failed {
                    handler_executed: true,
                },
            )
            .await;
        }
        // Cancellation may have elected its own terminal state;
        // either way, keep the handler's typed result in custody.
        return result;
    }
    finish_projected_tool(invocation, dispatch_state, lifecycle_outcome).await;
    result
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
