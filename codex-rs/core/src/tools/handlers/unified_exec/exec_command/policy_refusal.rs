//! Owns the tool output of a command that validation policy did not start.

use codex_code_mode::command_outcome::ExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::tools::context::FunctionToolOutput;

pub(super) struct PolicyRefusalOutput {
    output: FunctionToolOutput,
    reason: &'static str,
}

impl codex_tools::ToolOutput for PolicyRefusalOutput {
    fn log_preview(&self) -> String { self.output.log_preview() }
    fn success_for_logging(&self) -> bool { false }
    fn sampling_request_signal(&self) -> Option<serde_json::Value> {
        self.output.sampling_request_signal()
    }
    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        self.output.projection_metadata()
    }
    fn to_response_item(&self, call_id: &str, payload: &codex_tools::ToolPayload)
        -> codex_protocol::models::ResponseInputItem
    { self.output.to_response_item(call_id, payload) }
    fn code_mode_result(&self, _: &codex_tools::ToolPayload) -> serde_json::Value {
        let mut failure = ToolFailure::no_effects(ToolFailureCode::PermissionDenied, self.reason);
        failure.details = Some(serde_json::Value::Object(self.output.essential_inline.clone()));
        serde_json::json!({ "tool_failure": failure })
    }
}

/// A refusal is neither a failed execution nor a busy process.
pub(super) fn policy_refusal(reason: &'static str) -> PolicyRefusalOutput {
    let signal = serde_json::json!({
        "validation_policy_refusal": true,
        "execution_state": ExecutionState::NotStarted,
        "reason": reason,
    });
    let mut output = FunctionToolOutput::from_text(signal.to_string(), Some(false))
        .with_sampling_request_signal(signal.clone());
    output.essential_inline = signal.as_object().cloned().unwrap_or_default();
    PolicyRefusalOutput { output, reason }
}
