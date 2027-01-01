//! Owns the receipt returned for a started worker.

use codex_agent_task_store::IntegrationPlan;

use super::super::*;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SpawnAgentResult {
    pub(super) task_name: String,
    pub(super) assignment_id: String,
    pub(super) attempt_id: String,
    pub(super) integration_plan: IntegrationPlan,
    pub(super) overlap_warnings: Vec<codex_agent_task_store::TaskOverlapWarning>,
    pub(super) coverage_id: String,
    /// The worker whose unfinished work this one continues, also when the host noticed that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) takes_over: Option<String>,
    /// This call repeats an earlier one and started nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) already_started: bool,
}

impl SpawnAgentResult {
    fn display_value(&self) -> JsonValue {
        tool_output_code_mode_result(self, "spawn_agent")
    }
}

impl ToolOutput for SpawnAgentResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, "spawn_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        Some(codex_tools::ToolOutputProjectionMetadata::from_json(&self.display_value(), true))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        // The default uses spillable display text; retain the full original snapshot instead.
        Some(codex_tools::CanonicalToolResult::text(tool_output_json_text(self, "spawn_agent")))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, &self.display_value(), Some(true), "spawn_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, "spawn_agent")
    }
}
