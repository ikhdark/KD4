//! Shape the script packet before retention, then map the settled result
//! to JavaScript without changing the producer evidence or retained bytes.

use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use serde_json::Value as JsonValue;

use crate::FunctionCallError;
use crate::turn_timing::TurnTimingState;

use super::super::search_slices;
use super::bounded_failed_nested_json;
use super::bounded_serialized_json;
use sha2::Digest;
use sha2::Sha256;

pub(in crate::tools::code_mode) struct NestedScriptPacket {
    pub(in crate::tools::code_mode) result_value: JsonValue,
    pub(in crate::tools::code_mode) producer_result: Option<JsonValue>,
    pub(in crate::tools::code_mode) nested_failed: bool,
    pub(in crate::tools::code_mode) retained_output: String,
    pub(in crate::tools::code_mode) output_truncated: bool,
    pub(in crate::tools::code_mode) result_bytes: usize,
}

pub(in crate::tools::code_mode) fn prepare_packet(
    timing: &TurnTimingState,
    tool_name: &ToolName,
    native_name: Option<&str>,
    mut result_value: JsonValue,
    operation_history: Option<JsonValue>,
    recovery: Option<JsonValue>,
    outcome: ToolOutputOutcome,
) -> NestedScriptPacket {
    if let Some(recovery) = recovery {
        // Keep the native representation while exposing the retained recovery
        // route to JavaScript, not only to the later model-facing projection.
        if let Some(fields) = result_value.as_object_mut() {
            fields.insert("canonical_recovery".to_string(), recovery);
        } else if let Some(text) = result_value.as_str() {
            if let Ok(JsonValue::Object(mut fields)) = serde_json::from_str::<JsonValue>(text) {
                fields.insert("canonical_recovery".to_string(), recovery);
                result_value = JsonValue::String(JsonValue::Object(fields).to_string());
            } else {
                result_value = JsonValue::String(format!(
                    "{text}\n{}",
                    serde_json::json!({"canonical_recovery": recovery})
                ));
            }
        }
    }
    // Neither registry history nor JS-relative indexes are evidence of a
    // different producer result. Bind only the final, response-local rows.
    let mut slices = if native_name.is_some_and(codex_code_mode::is_read_name) {
        search_slices::mappings(&result_value)
    } else {
        Vec::new()
    };
    let producer_result = ((operation_history.is_some() || !slices.is_empty()) && result_value.is_object())
        .then(|| result_value.clone());
    for (index, mapping) in &mut slices {
        result_value["results"][*index]["value"]["utf16_slices"] = mapping.take();
    }
    if let Some(history) = operation_history
        && let Some(fields) = result_value.as_object_mut()
    {
        fields.entry("operation_history").or_insert(history);
    }
    if native_name.is_some_and(codex_code_mode::is_command_name)
        && result_value.get("output_reduced") == Some(&JsonValue::Bool(true))
    {
        timing.record_nested_tool_output_reduction();
    }
    // A failed nested result carries its remediation at the end of the
    // message, so bound it from both ends; a successful one keeps the existing
    // head-only bound. The byte budget is the same either way.
    let nested_failed = !matches!(
        outcome,
        ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
    );
    let bounded_result = |value: &JsonValue| if nested_failed {
        bounded_failed_nested_json(value)
    } else {
        bounded_serialized_json(value)
    };
    let mut packet = bounded_result(&result_value);
    // The read owner already fitted the exact page. Optional JavaScript
    // coordinates must not force narrower selectors or spill the page.
    if !slices.is_empty()
        && packet.2 > crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES
    {
        for (index, _) in slices {
            if let Some(value) = result_value["results"][index]["value"].as_object_mut() {
                value.shift_remove("utf16_slices");
            }
        }
        packet = bounded_result(&result_value);
    }
    let (retained_output, output_truncated, result_bytes) = packet;
    // The raw value is still the programmatic packet and its byte count is
    // still used for transport and custody. A fallback delivered to the
    // model must not expose a prefix of the raw MCP resource body.
    let (retained_output, output_truncated) = if result_value.get("mcp_resource_preview").is_some()
        && let Some(preview) = codex_code_mode::model_visible_tool_result(tool_name, &result_value)
    {
        let (output, _, _) = bounded_result(&preview);
        // A preview is not exact recovery even when it fits in the excerpt.
        (output, true)
    } else {
        (retained_output, output_truncated)
    };
    NestedScriptPacket {
        result_value,
        producer_result,
        nested_failed,
        retained_output,
        output_truncated,
        result_bytes,
    }
}

/// How the script learns that a call failed.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::tools::code_mode) enum FailureDelivery {
    Thrown,
    /// The owner returns its failures as data, so a script can overlook one.
    Returned,
}

impl FailureDelivery {
    /// Nothing for a call that did not fail.
    pub(in crate::tools::code_mode) fn of(outcome: ToolOutputOutcome, failure_is_error: bool) -> Option<Self> {
        matches!(outcome, ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut)
            .then_some(if failure_is_error { Self::Thrown } else { Self::Returned })
    }
}

pub(in crate::tools::code_mode) fn deliver_result(
    tool_name: &ToolName,
    failure: Option<FailureDelivery>,
    oversized: bool,
    result_value: &JsonValue,
    script_result: JsonValue,
) -> Result<JsonValue, FunctionCallError> {
    if failure == Some(FailureDelivery::Thrown) {
        let failure = result_value.get("tool_failure").and_then(|value| {
            use serde::Deserialize;
            if oversized {
                // Avoid decoding and allocating the original bulky details
                // only to discard them. Preserve the owner's control fields.
                let controls = value.as_object()?.iter()
                    .filter(|(key, _)| key.as_str() != "details")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                codex_protocol::tool_failure::ToolFailure::deserialize(JsonValue::Object(controls)).ok()
            } else {
                codex_protocol::tool_failure::ToolFailure::deserialize(value).ok()
            }
        });
        let failure = match failure {
            Some(mut failure) => {
                if oversized {
                    failure.details = Some(script_result);
                }
                failure
            }
            None => {
                let mut failure = codex_protocol::tool_failure::ToolFailure::new(
                    codex_protocol::tool_failure::ToolFailureCode::Failed,
                    format!("tool `{tool_name}` returned a failed result"),
                );
                failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
                failure.details = Some(script_result);
                failure
            }
        };
        return Err(FunctionCallError::structured(failure));
    }
    // Promise fulfillment means the result was delivered, not that the tool
    // succeeded. For failures deliberately returned as data, expose the
    // owner's verdict to JS without changing the
    // canonical payload, its retention, or the model projection.
    let mut script_result = script_result;
    if failure == Some(FailureDelivery::Returned)
        && let Some(fields) = script_result.as_object_mut()
    {
        fields.insert("success".into(), JsonValue::Bool(false));
    }
    Ok(script_result)
}

/// What JavaScript receives once storage of the settled result is arranged.
pub(in crate::tools::code_mode) fn settled_script_value(
    large_result_receipt: Option<JsonValue>,
    result_value: &JsonValue,
    nested_call_id: &str,
    packet_ordinal: usize,
    native_name: Option<&str>,
    patch_input_unchanged: bool,
) -> JsonValue {
    let mut script_result = large_result_receipt.unwrap_or_else(|| {
        let value = result_value.clone();
        if native_name.is_some_and(codex_code_mode::is_command_name) {
            script_visible_nested_result(value, nested_call_id, packet_ordinal)
        } else {
            value
        }
    });
    // Helpers may use a publication for readback or a compensating
    // mutation only when it belongs to their exact request. Keep the
    // executed receipt and operation history intact on a hook rewrite.
    if native_name == Some("apply_patch")
        && script_result["historical_receipt"] != true
        && script_result["manifest"].is_array()
    {
        script_result["patch_input_unchanged"] = JsonValue::Bool(patch_input_unchanged);
    }
    script_result
}

/// A limit on a command's output shortens what a print shows, never what the script works on.
pub(in crate::tools::code_mode) fn give_whole_output(
    script_result: &mut JsonValue,
    whole: impl FnOnce() -> Option<codex_tools::CanonicalToolResult>,
) {
    if script_result["output_reduced"] != true || !script_result["output"].is_string() {
        return;
    }
    let Some(whole) = whole()
        .filter(|whole| whole.complete)
        .and_then(|whole| String::from_utf8(whole.bytes).ok())
    else {
        return;
    };
    let shown = std::mem::replace(&mut script_result["output"], whole.into());
    script_result["output_reduced"] = false.into();
    script_result["current_chunk_display_complete"] = true.into();
    script_result["output_complete"] = (script_result["streams_complete"] == true).into();
    script_result[codex_code_mode::PRINTED_OUTPUT_FIELD] = shown;
}

/// Remove nondeterministic diagnostics, not lifecycle or recovery controls.
/// The unprojected result has already been retained for session diagnostics.
pub(in crate::tools::code_mode) fn script_visible_nested_result(
    mut value: JsonValue,
    call_id: &str,
    position: usize,
) -> JsonValue {
    if let Some(object) = value.as_object_mut() {
        for key in [
            "wall_time_seconds",
            "original_token_count",
            "original_token_count_is_approximate",
        ] {
            object.remove(key);
        }
        if object.contains_key("chunk_id") {
            let mut hash = Sha256::new();
            hash.update(b"command-chunk-v1\0");
            hash.update((call_id.len() as u64).to_be_bytes());
            hash.update(call_id.as_bytes());
            hash.update((position as u64).to_be_bytes());
            object.insert("chunk_id".to_string(), hex::encode(hash.finalize()).into());
        }
    }
    value
}
