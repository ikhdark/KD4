//! Owns the entry of a dispatch into its handler.

use codex_tools::ToolName;

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::tool_dispatch_trace::mark_tool_handler_entry;
use crate::tools::tool_dispatch_trace::mark_tool_handler_exit;
use super::result::AnyToolResult;
use super::runtime::CoreToolRuntime;
use super::runtime::ToolExecutionTiming;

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
        // The dispatch gate is shared with cancellation. If cancellation won
        // before handler entry, this search could not have reached spawn.
        if !dispatch_state.handler_started()
            && tool.semantic_tool_name() == ToolName::plain("file_search")
        {
            return Err(crate::tools::handlers::file_search_cancelled_before_launch(
                &invocation,
                /*handler_entered*/ false,
            ));
        }
        return Err(FunctionCallError::RespondToModel(
            "tool cancelled before handler entry".into(),
        ));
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
        .record_tool_handler_entry(invocation.tool_name.name.as_str());
    mark_tool_handler_entry();
    if let Some(output) = crate::offline_driver::settle_tool_call(&invocation).await {
        mark_tool_handler_exit();
        drop(tool_execution_timing_guard);
        crate::tools::parallel::wait_for_workspace_baseline().await;
        return Ok(AnyToolResult::new(invocation.call_id, invocation.payload, output?));
    }
    // Keep the reservation through the first poll: constructing an async
    // handler future alone does not start its body.
    let observer = invocation
        .step_context
        .turn
        .turn_timing_state
        .structural_observer(&invocation.call_id);
    let mut handler = Box::pin(observer.scope(tool.handle(invocation.clone())));
    let first_poll = std::future::poll_fn(|cx| {
        let result = std::future::Future::poll(handler.as_mut(), cx);
        crate::elicitation::settle_pending_dispatch();
        std::task::Poll::Ready(result)
    }).await;
    let output = match first_poll {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => handler.await,
    };
    mark_tool_handler_exit();
    drop(tool_execution_timing_guard);
    // Early argument failures must also settle capture before post-tool hooks.
    crate::tools::parallel::wait_for_workspace_baseline().await;
    Ok(AnyToolResult::new(invocation.call_id, invocation.payload, output?))
}
