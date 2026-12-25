//! The conversation failure items of model-issued Code Mode calls.

use codex_tools::ToolOutputOutcome;
use serde_json::Value;

use super::ToolCallRuntime;
use crate::tools::parallel::direct_settlement::ReturnedDirectCall;
use crate::tools::registry::AnyToolResult;

impl ToolCallRuntime {
    pub(super) fn report_code_mode_failure(
        &self,
        tool: &codex_tools::ToolName,
        call_id: &str,
        cell: Option<&str>,
        message: &str,
    ) {
        crate::tools::code_mode::failure_ui::report(
            &self.session, &self.step_context.turn, &tool.to_string(), call_id, cell, message,
        );
    }

}

impl ReturnedDirectCall<'_> {
    pub(super) fn report_unsuccessful_result(
        &self,
        response: &AnyToolResult,
        signal: Option<&Value>,
        fixes_turn_outcome: bool,
        owner_key: Option<&str>,
    ) {
        // Runtime packets already publish their cell and nested
        // items. Wrapper failures and aborted dispatches do not.
        let report = |message: &str| self.runtime.report_code_mode_failure(
            &self.semantic_tool_name, &self.call.call_id, owner_key, message,
        );
        if let Some(signal) = signal {
            for key in ["post_tool_context_error", "required_accounting_error"] {
                if let Some(message) = signal[key].as_str() {
                    report(message);
                }
            }
        }
        if response.result.model_delivery_unavailable() {
            report(crate::tools::registry::UNAVAILABLE_MODEL_PROJECTION);
        }
        if owner_key.is_none()
            && (matches!(response.outcome_context().outcome, ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut)
                || fixes_turn_outcome)
        {
            let reason = response.result.tool_failure().map(|failure| failure.message)
                .unwrap_or_else(|| response.result.log_preview());
            report(&reason);
        }
    }
}
