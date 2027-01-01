//! Owns the output of a tool search.

use codex_protocol::models::ResponseInputItem;
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::RESOLVE_OMITTED_TOOL_ARGUMENT;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;
use codex_tools::code_mode_tool_search_result;
use codex_tools::telemetry_preview_json;
use serde_json::Value as JsonValue;

#[derive(Clone)]
pub struct ToolSearchOutput {
    pub search_complete: bool,
    pub(crate) reason_codes: Vec<JsonValue>,
    pub tools: Vec<JsonValue>,
    pub omitted_result_count: usize,
    pub activated_omitted_tools: Vec<String>,
    pub unactivated_matches: Vec<String>,
    pub unmatched_identifiers: Vec<String>,
    pub exact_name_ambiguity: Option<JsonValue>,
}

impl ToolSearchOutput {
    pub(crate) fn serialization_error(err: serde_json::Error) -> String {
        format!("failed to serialize tool_search output: {err}")
    }

    fn status(&self) -> CodeModeToolSearchStatus {
        if self.search_complete {
            CodeModeToolSearchStatus::Completed
        } else {
            CodeModeToolSearchStatus::Incomplete
        }
    }
}

impl ToolOutput for ToolSearchOutput {
    fn log_preview(&self) -> String {
        telemetry_preview_json(&self.tools)
            .unwrap_or_else(Self::serialization_error)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        self.status().response_item(
            call_id.to_string(),
            self.tools.clone(),
            Some(self.omitted_result_count),
        )
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        let mut result = code_mode_tool_search_result(
            self.status(),
            self.tools.clone(),
            Some(self.omitted_result_count),
        );
        if !self.reason_codes.is_empty() {
            result["reason_codes"] = JsonValue::Array(self.reason_codes.clone());
        }
        if !self.activated_omitted_tools.is_empty() {
            result["activated_omitted_tools"] = serde_json::json!(self.activated_omitted_tools);
            result["resolution"] = serde_json::json!({"helper":"resolve_tool", "argument": RESOLVE_OMITTED_TOOL_ARGUMENT});
        }
        if !self.unactivated_matches.is_empty() {
            result["unactivated_matches"] = serde_json::json!(self.unactivated_matches);
        }
        if !self.unmatched_identifiers.is_empty() {
            result["unmatched_identifiers"] = serde_json::json!(self.unmatched_identifiers);
        }
        if let Some(ambiguity) = &self.exact_name_ambiguity {
            result["exact_name_ambiguity"] = ambiguity.clone();
        }
        result
    }
}
