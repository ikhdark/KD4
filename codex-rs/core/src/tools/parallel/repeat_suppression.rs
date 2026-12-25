//! Owns the answer given instead of repeating a call already proved redundant.

use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolOutputOutcome;

use crate::tools::parallel::ToolCallRuntime;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;

pub(in crate::tools::parallel) fn reused_failure_diagnosis(
    tool_name: &codex_tools::ToolName,
    failure_fingerprint: &str,
) -> String {
    serde_json::json!({
        "kind": "reused_failure_diagnosis",
        "tool_name": tool_name.to_string(),
        "failure_fingerprint": failure_fingerprint,
        "executed": false,
        "outcome": ToolOutputOutcome::Skipped,
        "retry_condition": "changed_action_or_relevant_state",
        "required_action": "change_route_or_state",
        "reason": "Execution was suppressed because this action previously produced the same failure fingerprint against the observed unchanged state. This is reused failure evidence, not a new execution or a determination that the underlying failure is permanent.",
        "next_action": "Do not repeat this call with unchanged arguments; change the action or relevant state before the next call.",
    })
    .to_string()
}

impl ToolCallRuntime {
    pub(in crate::tools::parallel) fn suppressed_function_response(
        &self,
        call: ToolCall,
        timing: &crate::tools::parallel::ToolDispatchTiming,
        message: String,
        success: Option<bool>,
    ) -> ResponseInputItem {
        let output = crate::tools::context::FunctionToolOutput::from_text(message, success);
        let result = AnyToolResult::new(call.call_id.clone(), call.payload, Box::new(output));
        let response = result.response();
        self.measure_undispatched_result(&call.call_id, timing, &Ok(result));
        timing.record_outcome(codex_turn_timing::ToolDispatchOutcome::Skipped.as_str());
        timing.mark_output_collected();
        response
    }
}
