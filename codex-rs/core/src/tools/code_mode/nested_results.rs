//! Nested-result recovery, bounded previews, and exact duplicate detection.

use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;

use super::CodeModeNestedResultEvidence;

pub(super) mod already_shown;
mod compaction;
mod preview;
mod retention;
pub(super) mod script;

pub(super) use compaction::compact_emitted_native_read;
pub(super) use compaction::compact_emitted_packet_recovery;
pub(super) use compaction::compact_escaped_command_display;
pub(super) use compaction::compact_exact_failed_command_streams;
pub(super) use compaction::is_complete_text_read;
pub(super) use compaction::is_complete_structured_read;
pub(super) use already_shown::directory_covers_command;
pub(super) use already_shown::nested_failure_delivery_identity;
pub(super) use already_shown::nested_output_fingerprints;
pub(super) use already_shown::nested_result_already_emitted;
pub(super) use already_shown::script_error_body;
pub(super) use already_shown::unique_reported_native_failure;
pub(super) use preview::bounded_failed_nested_json;
pub(super) use preview::bounded_failed_nested_text;
pub(super) use preview::bounded_serialized_json;
pub(super) use preview::retained_nested_output;
pub(super) use retention::CanonicalRetention;
pub(super) use retention::RecoveryView;
pub(super) use retention::artifact_reference;
pub(super) use retention::byte_recovery;
pub(super) use retention::pending_reference;
pub(super) use retention::retain_bulk_settled_result;
pub(super) use retention::retain_failed_dispatch_result;
pub(super) use retention::retention_failure;
pub(super) use retention::settle_packet_recovery;
use preview::ceil_char_boundary;
use preview::floor_char_boundary;
use retention::INLINE_RECOVERY_BYTES;

pub(super) fn nested_result_content_items(
    nested_results: Vec<CodeModeNestedResultEvidence>,
    presentations: &std::collections::BTreeMap<usize, (String, bool)>,
) -> Vec<FunctionCallOutputContentItem> {
    nested_results
        .into_iter()
        .map(|result| {
            let (text, output_truncated) = presentations.get(&result.ordinal)
                .map(|(text, truncated)| (text.as_str(), *truncated))
                .unwrap_or((&result.output, result.output_truncated));
            let value = serde_json::from_str(text)
                .unwrap_or_else(|_| JsonValue::String(text.to_owned()));
            let value = model_visible_nested_result(&ToolName::plain(&result.tool_name), value);
            FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "call_id": result.call_id,
                    "tool_name": result.tool_name,
                    "output_truncated": output_truncated,
                    "result": value,
                })
                .to_string(),
            }
        })
        .collect()
}

pub(super) use codex_protocol::artifact::script_pages::MAX_INLINE_RUNTIME_RESULT_BYTES;

// Presentation only: never use this projection for a JavaScript tool return.
fn model_visible_nested_result(tool: &ToolName, value: JsonValue) -> JsonValue {
    codex_code_mode::model_visible_tool_result(tool, &value).unwrap_or(value)
}
