//! Owns the marker that a tool result never reached the model.

use codex_protocol::models::ResponseItem;

pub const UNAVAILABLE_MODEL_PROJECTION: &str =
    "Tool execution completed, but its full result could not be preserved for model delivery.";

pub const MODEL_DELIVERY_UNAVAILABLE_PREFIX: &str = "<tool_result_delivery_unavailable>";

pub fn is_model_delivery_unavailable_receipt(item: &ResponseItem, call_id: &str) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice() else {
        return false;
    };
    role == "developer"
        && text
            .strip_prefix(MODEL_DELIVERY_UNAVAILABLE_PREFIX)
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .is_some_and(|value| value["version"] == 1 && value["call_id"] == call_id)
}

/// Pairing repairs provider ordering; it does not attest model delivery.
/// Only an immediately adjacent host receipt can qualify a matching result.
pub fn is_unavailable_tool_result(item: &ResponseItem, next: Option<&ResponseItem>) -> bool {
    let call_id = match item {
        ResponseItem::FunctionCallOutput { call_id, output, .. }
        | ResponseItem::CustomToolCallOutput { call_id, output, .. } => {
            if output.body.to_text().is_some_and(|text| text == UNAVAILABLE_MODEL_PROJECTION) {
                return true;
            }
            call_id
        }
        ResponseItem::ToolSearchOutput { call_id: Some(call_id), execution, status, .. }
            if execution == codex_tools::CodeModeToolSearchStatus::EXECUTION =>
        {
            if status != codex_tools::CodeModeToolSearchStatus::Completed.as_str() {
                return true;
            }
            call_id
        }
        _ => return false,
    };
    crate::tool_occurrence::is_missing_result(item)
        || next.is_some_and(|next| is_model_delivery_unavailable_receipt(next, call_id))
}
