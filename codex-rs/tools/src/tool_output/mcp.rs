//! Owns how an MCP result acts as a tool output.

use std::sync::Arc;

use codex_protocol::models::ResponseInputItem;
use codex_utils_output_truncation::OutputDiagnosticClass as ToolOutputDiagnosticClass;
use serde_json::Value as JsonValue;

use crate::ToolPayload;
use super::ToolOutput;
use super::canonical::CanonicalToolResult;
use super::control_projection::essential_projection_fields;
use super::control_projection::merge_projection_values;
use super::outcome::ToolOutputOutcome;
use super::projection_metadata::ToolOutputProjectionFragment;
use super::projection_metadata::ToolOutputProjectionFragmentKind;
use super::projection_metadata::ToolOutputProjectionMetadata;
use super::telemetry::telemetry_preview_body;
use super::telemetry::telemetry_preview_joined_parts;
use super::telemetry::telemetry_preview_json;

impl ToolOutputProjectionMetadata {
    /// Build metadata from the immutable native MCP result and its raw JSON.
    pub fn from_mcp_json(result: &codex_protocol::mcp::CallToolResult, value: &JsonValue) -> Self {
        let serialized: Arc<str> = Arc::from(value.to_string());
        let mut fragments = Vec::new();
        if result.is_error == Some(true) {
            fragments.push(ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                "MCP tool result reported is_error=true",
            ));
        }
        fragments.push(ToolOutputProjectionFragment::new(
            ToolOutputProjectionFragmentKind::ContextualSpillableText,
            Arc::clone(&serialized),
        ));
        Self {
            outcome: ToolOutputOutcome::from_success(result.success()),
            diagnostic_class: if result.is_error == Some(true) {
                ToolOutputDiagnosticClass::HighSignal
            } else {
                ToolOutputDiagnosticClass::Normal
            },
            fragments,
            spillable_text: vec![serialized],
            essential_inline: {
                let mut essential = serde_json::json!({
                    "is_error": result.is_error,
                    "content_items": result.content.len(),
                    "has_structured_content": result.structured_content.is_some(),
                    "has_meta": result.meta.is_some(),
                });
                merge_projection_values(&mut essential, essential_projection_fields(value));
                essential
            },
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        }
    }
}

impl ToolOutput for codex_protocol::mcp::CallToolResult {
    fn log_preview(&self) -> String {
        if self.structured_content.is_none()
            && self.content.iter().all(|item| item["type"] == "text"
                && item["text"].is_string()
                && item.get("_meta").and_then(|meta| meta.get("codex/encryptedContent"))
                    .and_then(JsonValue::as_bool) != Some(true))
        {
            // This provider shape is just a newline join. Borrow text directly
            // instead of constructing and flattening a full provider payload.
            let error = (!self.success()).then_some(Self::ERROR_NOTICE);
            return telemetry_preview_joined_parts(error.into_iter().chain(
                self.content.iter().filter_map(|item| item["text"].as_str()),
            )).unwrap_or_default();
        }
        let output = self.as_function_call_output_payload();
        telemetry_preview_body(&output.body).unwrap_or_else(|| {
            telemetry_preview_json(&output).unwrap_or_else(|error| error.to_string())
        })
    }

    fn success_for_logging(&self) -> bool {
        self.success()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let value = serde_json::to_value(self).ok()?;
        Some(ToolOutputProjectionMetadata::from_mcp_json(self, &value))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::McpToolCallOutput {
            call_id: call_id.to_string(),
            output: self.clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        mcp_code_mode_result(self)
    }
}

pub fn mcp_serialization_error(err: impl std::fmt::Display) -> String {
    format!("failed to serialize mcp result: {err}")
}

pub(super) fn mcp_code_mode_result(output: &codex_protocol::mcp::CallToolResult) -> JsonValue {
    serde_json::to_value(output)
        .unwrap_or_else(|err| JsonValue::String(mcp_serialization_error(err)))
}
