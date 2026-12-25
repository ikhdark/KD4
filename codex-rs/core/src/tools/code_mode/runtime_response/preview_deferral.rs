//! Owns when an inline preview gives way to the call's directory entry.

use serde_json::Value as JsonValue;

use crate::tools::code_mode::nested_results::bounded_serialized_json;
use crate::tools::code_mode::nested_results::directory_covers_command;
use crate::tools::code_mode::nested_results::is_complete_structured_read;
use crate::tools::code_mode::nested_results::is_complete_text_read;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;

use super::retained_results::RetainedResults;

const SEE_DIRECTORY_SUMMARY: &str =
    "nested_result_recovery_directory: matching call_id, outcome.summary and outcome.recovery";
const SEE_DIRECTORY_RESULT: &str =
    "nested_result_recovery_directory: matching call_id, outcome.result";

/// Must run before the entry's result is compacted or moved to storage.
pub(super) fn complete_read_summary(entry: &JsonValue, script_failed: bool) -> Option<JsonValue> {
    // A retained text or structured selection already has an exact recovery
    // recipe. Keep its source identity, not a truncated graph preview.
    if script_failed
        && entry["failed"] == false
        && entry["tool_name"] == "read_file"
        && let Some(result) = entry.pointer("/outcome/result")
        && result["retained_artifact_complete"] == true
        && (is_complete_structured_read(result) || is_complete_text_read(result))
    {
        Some(serde_json::json!({
            "path": result["path"],
            "environment_id": result["environment_id"],
            "source_sha256": result["source_sha256"],
            "complete": result["complete"],
            "file_complete": result["file_complete"],
            "canonical_bytes": result["canonical_bytes"],
            "total_lines": result["total_lines"],
        }))
    } else {
        None
    }
}

pub(super) fn defer_inline_preview(
    ordinal: usize,
    entry: &mut JsonValue,
    read_summary: Option<JsonValue>,
    script_failed: bool,
    nested_results: &[CodeModeNestedResultEvidence],
    retained: &mut RetainedResults,
) {
    if script_failed && !retained.nested_presentations.contains_key(&ordinal)
        && nested_results.iter().any(|preview| preview.ordinal == ordinal
            && directory_covers_command(preview, entry))
    {
        retained.covered_commands.push(ordinal);
    }
    if script_failed
        && entry["failed"] == false
        && entry["outcome"]["recovery"]["tool"] == crate::tools::command_output_artifact::READ_TOOL_OUTPUT_TOOL_NAME
        && entry["outcome"]["recovery"]["arguments"]["artifact_id"]
            == entry["outcome"]["artifact_id"]
        && entry["outcome"]["artifact_id"].is_string()
    {
        if let Some(summary) = read_summary {
            entry["outcome"]["summary"] = summary;
        }
        if entry["outcome"]["summary"].is_object() {
            retained.nested_presentations.entry(ordinal).or_insert_with(|| (
                serde_json::json!({"see":SEE_DIRECTORY_SUMMARY}).to_string(),
                true,
            ));
        }
    }
    // Don't print a truncated success preview or a settled raw
    // read twice. The inline result must reproduce the preview
    // for this exact call; a locator alone is not equivalent.
    if let Some(preview) = nested_results.iter().find(|r| r.ordinal == ordinal)
        && !preview.failed
        && entry["call_id"].as_str() == Some(preview.call_id.as_str())
        && entry["tool_name"].as_str() == Some(preview.tool_name.as_str())
        && entry["failed"] == false
        && let Some(full) = entry.pointer("/outcome/result")
        && (preview.output_truncated
            || (script_failed && preview.tool_name == "read_file"
                && full["read_mode"] == "byte_ranges"))
        && (!codex_code_mode::is_read_name(&preview.tool_name)
            || full["complete"] == true)
        && !retained.nested_presentations.contains_key(&ordinal)
        && bounded_serialized_json(full).0 == preview.output
    {
        retained.nested_presentations.insert(ordinal, (
            serde_json::json!({"see":SEE_DIRECTORY_RESULT}).to_string(),
            true,
        ));
    }
}
