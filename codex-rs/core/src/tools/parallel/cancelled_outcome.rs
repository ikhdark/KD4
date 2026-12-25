//! Owns the single terminal result of a cancelled dispatch.

use crate::tools::context::AbortedToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;

impl ToolCallRuntime {
    pub(in crate::tools::parallel) fn aborted_response(call: &ToolCall, secs: f32, invocation: &ToolInvocation) -> AnyToolResult {
        AnyToolResult::new(
            call.call_id.clone(),
            call.payload.clone(),
            Box::new(AbortedToolOutput {
                message: Self::abort_message_for(invocation, call, secs),
                recovery: None,
            }),
        )
    }

    /// Renders a cancelled call from whatever origin recorded itself.
    ///
    /// The call's own cause wins over the turn's: a nested runtime deadline is
    /// more specific than the turn tearing down around it. Only a cancellation
    /// no origin recorded falls back to the historical user wording.
    pub(in crate::tools::parallel) fn abort_message_for(invocation: &ToolInvocation, call: &ToolCall, secs: f32) -> String {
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
