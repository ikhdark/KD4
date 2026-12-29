//! Owns the entry of a dispatch into its handler.

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::tool_dispatch_trace::mark_tool_handler_entry;
use crate::tools::tool_dispatch_trace::mark_tool_handler_exit;
use super::result::AnyToolResult;
use super::runtime::CoreToolRuntime;
use super::runtime::ToolExecutionTiming;

const CANCELLED_BEFORE_START: &str = "The call was cancelled before it started.";

pub(super) async fn handle_any_tool(
    tool: &dyn CoreToolRuntime,
    invocation: ToolInvocation,
    dispatch_state: &ToolDispatchState,
    attempt: &crate::tools::operation_history::OperationAttempt,
) -> Result<AnyToolResult, FunctionCallError> {
    if !tool.prepares_during_workspace_baseline() {
        crate::tools::parallel::wait_for_workspace_baseline().await;
    }
    if !dispatch_state.try_start_handler(attempt) {
        return Err(FunctionCallError::cancelled_before_execution(CANCELLED_BEFORE_START));
    }
    let tool_execution_timing_guard =
        matches!(tool.tool_execution_timing(), ToolExecutionTiming::Handler).then(|| {
            invocation
                .step_context
                .turn
                .turn_timing_state
                .begin_tool_execution()
        });
    invocation
        .step_context
        .turn
        .turn_timing_state
        .record_tool_handler_entry(&invocation.tool_name.to_string());
    mark_tool_handler_entry();
    if let Some(output) = crate::offline_driver::settle_tool_call(&invocation).await {
        mark_tool_handler_exit();
        drop(tool_execution_timing_guard);
        crate::tools::parallel::wait_for_workspace_baseline().await;
        return Ok(AnyToolResult::new(invocation.call_id, invocation.payload, output?));
    }
    let observer = invocation
        .step_context
        .turn
        .turn_timing_state
        .structural_observer(&invocation.call_id);
    let output = Box::pin(observer.scope(tool.handle(invocation.clone()))).await;
    mark_tool_handler_exit();
    drop(tool_execution_timing_guard);
    // Early argument failures must also settle capture before post-tool hooks.
    crate::tools::parallel::wait_for_workspace_baseline().await;
    Ok(AnyToolResult::new(invocation.call_id, invocation.payload, output?))
}
