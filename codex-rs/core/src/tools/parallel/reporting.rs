//! The conversation failure items of model-issued Code Mode calls.

use super::ToolCallRuntime;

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
