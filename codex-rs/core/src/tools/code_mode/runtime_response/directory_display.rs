//! Owns the shortened display copy of the recovery directory.

use serde_json::Value as JsonValue;

use crate::tools::code_mode::nested_results::compact_escaped_command_display;
use crate::tools::code_mode::nested_results::compact_exact_failed_command_streams;
use crate::tools::code_mode::receipt_status::no_effects;

const SEE_SCRIPT_ERROR: &str = "Script error: tool_failure for this call_id";

pub(super) fn compact_directory_display(
    directory: &mut JsonValue,
    emitted: &str,
    reported: Option<&JsonValue>,
    projected_call: Option<&str>,
    preserve_emitted_prefix_offsets: &mut bool,
) -> bool {
    let mut compacted = false;
    if let Some(entries) = directory["nested_result_recovery_directory"].as_array_mut() {
        for entry in entries {
            let compacted_escaped = compact_escaped_command_display(entry, emitted);
            *preserve_emitted_prefix_offsets |= compacted_escaped;
            compacted |= compacted_escaped;
            compacted |= compact_exact_failed_command_streams(entry);
            // The launch and every observation can carry the same
            // empty retry advisory. Compact only this display copy;
            // the canonical directory above retains each exact result.
            if entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
                && let Some(id) = entry["call_id"].as_str()
                && entry.pointer("/outcome/result/operation_history/instance/call_id")
                    .and_then(serde_json::Value::as_str) == Some(id)
                && let Some(result) = entry.pointer_mut("/outcome/result")
                    .and_then(serde_json::Value::as_object_mut)
            {
                compacted |= codex_code_mode::omit_first_attempt_history(result);
            }
            // Keep the full record in canonical_text. Failure fitting
            // reserves the diagnostic before this display copy.
            if entry["failed"] == true
                && let Some(call_id) = entry["call_id"].as_str()
                && let Some(failure) = entry.pointer("/outcome/result/tool_failure")
                && failure.pointer("/details/operation_history/parameters_and_original_result/call_id")
                    .and_then(JsonValue::as_str) == Some(call_id)
                && no_effects(failure)
                && failure["live_operations"].as_array().is_some_and(Vec::is_empty)
                && (reported.and_then(|v| v.get("tool_failure")) == Some(failure)
                    || projected_call == Some(call_id))
            {
                entry["outcome"]["result"]["tool_failure"] =
                    serde_json::json!({"see":SEE_SCRIPT_ERROR});
                compacted = true;
            }
        }
    }
    compacted
}
