use codex_protocol::ToolName;
use serde_json::Value;

use super::exact_byte_selector_key;
use crate::RetrievalAvailability;
use crate::command_outcome::ExecutionState;
use serde_json::Map;

const COMPACT_ROOTS: &str =
    "routine launch fields omitted; the result object keeps the full receipt";

/// Digests and resource use serve scripts, which read them from the result. No print carries them.
pub const SCRIPT_ONLY_COMMAND_FACTS: [&str; 2] = ["stream_digests", "process_resources"];

// A projection may use the declared state without certifying process exit.
// Checks requiring corroboration must still inspect process_exited separately.
pub(super) fn exited_without_handle(raw: &Value) -> bool {
    raw["execution_state"] == ExecutionState::Exited.as_str() && raw["session_id"].is_null()
}

fn complete_capture(reference: &Value) -> bool {
    reference["capture_complete"] == true && reference["missing_bytes"] == 0
}

/// Capture and retrieval are independent. Neither fact proves artifact identity.
pub fn available_capture(reference: &Value) -> bool {
    complete_capture(reference)
        && reference["retrieval_availability"] == RetrievalAvailability::Available.as_str()
}

pub(super) fn project_command(
    tool: &ToolName,
    object: &serde_json::Map<String, Value>,
    projected: &mut serde_json::Map<String, Value>,
) {
    // Chunk IDs identify transport frames, not resumable commands or artifacts.
    projected.shift_remove("chunk_id");
    for key in SCRIPT_ONLY_COMMAND_FACTS {
        projected.shift_remove(key);
    }
    for key in [
        "raw_output_artifact_error",
        "raw_output_artifact_retention_limit_reason",
        "output_decoding_notice",
    ] {
        if projected.get(key) == Some(&Value::Null) {
            projected.shift_remove(key);
        }
    }
    if projected.get("raw_output_artifact_retention_limit_hit") == Some(&Value::Bool(false)) {
        projected.shift_remove("raw_output_artifact_retention_limit_hit");
    }
    // Omit only facts implied by an explicit, matching control field.
    // Contradictions and unknown lifecycle states must remain diagnosable.
    let exited = object.get("execution_state").and_then(Value::as_str) == Some(ExecutionState::Exited.as_str());
    if exited {
        for key in ["process_exited", "output_drained"] {
            if object.get(key) == Some(&Value::Bool(true)) {
                projected.shift_remove(key);
            }
        }
    }
    if object.get("output_complete") == Some(&Value::Bool(true))
        && object.get("output_reduced") == Some(&Value::Bool(false))
    {
        projected.shift_remove("output_reduced");
        // Every retained byte is already in view, so the locator recovers
        // nothing; direct responses likewise name it only when reduced.
        // Scripts keep both fields, and history pins carry their own.
        projected.shift_remove("raw_output_artifact_id");
        projected.shift_remove("raw_output_artifact_bytes");
        // The same holds for its reference once the exited command's whole,
        // completely captured log is this view. Polls and partial captures keep it.
        if exited
            && object.get("session_id").is_none_or(Value::is_null)
            && object.get("streams_complete") == Some(&Value::Bool(true))
            && object.get("output_reference").is_some_and(complete_capture)
        {
            projected.shift_remove("output_reference");
        }
    }
    // Routine launch provenance repeats per call and often outweighs the
    // command output. Print what ran; anything unusual keeps the receipt.
    if let Some(receipt) = object
        .get("environment_receipt")
        .and_then(routine_launch_receipt)
    {
        projected.insert("environment_receipt".into(), receipt);
    }
    // These are exact script inputs, not a second copy to spend the cell's
    // display budget on. Scripts can explicitly emit selected stream data.
    // A script reads these booleans under their own names. Presentation names
    // the scope, so that this poll is not taken for the cumulative transcript.
    if let Some(reduced) = object.get("output_reduced").and_then(Value::as_bool) {
        projected.insert(
            "current_chunk_display_complete".into(),
            Value::Bool(!reduced),
        );
        projected.shift_remove("output_reduced");
    }
    if let Some(complete) = object.get("streams_complete").and_then(Value::as_bool) {
        projected.insert("cumulative_streams_complete".into(), Value::Bool(complete));
        projected.shift_remove("streams_complete");
    }
    // A producer that emits this field also knows capture finalization and
    // exact aggregation, which these envelope fields cannot show. Print the
    // value a script reads; derive it only for envelopes that lack it.
    if object
        .get("raw_output_artifact_id")
        .is_some_and(Value::is_string)
        && !object
            .get("retained_artifact_complete")
            .is_some_and(Value::is_boolean)
    {
        let complete = object.get("process_exited") == Some(&Value::Bool(true))
            && object.get("session_id").is_none_or(Value::is_null)
            && object
                .get("raw_output_artifact_error")
                .is_none_or(Value::is_null)
            && object.get("raw_output_artifact_retention_limit_hit")
                == Some(&Value::Bool(false));
        projected.insert("retained_artifact_complete".into(), Value::Bool(complete));
    }
    projected.shift_remove("output_complete");
    // SGR color is presentation, not command evidence. Keep the original
    // receipt and its exact recovery route whenever this display differs.
    // In particular, an incomplete or still-writing artifact cannot back
    // a lossy preview, so leave those results untouched.
    if tool.name == "exec_command"
        && object.get("retained_artifact_complete") == Some(&Value::Bool(true))
        && object.get("output_reference").is_some_and(complete_capture)
        && let Some(id) = object.get("raw_output_artifact_id").filter(|value| value.is_string())
        && let Some(output) = object.get("output").and_then(Value::as_str)
        && let Some(normalized) = strip_command_sgr(output)
    {
        projected.insert("output".into(), Value::String(normalized));
        projected.insert("output_display_normalized".into(), Value::String("ansi_sgr_only".into()));
        projected.insert("raw_output_artifact_id".into(), id.clone());
        if let Some(bytes) = object.get("raw_output_artifact_bytes") {
            projected.insert("raw_output_artifact_bytes".into(), bytes.clone());
        }
        if let Some(reference) = object.get("output_reference") {
            projected.insert("output_reference".into(), reference.clone());
        }
    }
}

pub(super) fn compact_command_recovery(raw: &Value, object: &mut serde_json::Map<String, Value>) {
    // The standalone selector duplicates only the first part of the
    // callable recovery recipe, which may cover several omitted ranges.
    if let (Some(selector), Some(recovery)) =
        (object.get("recovery_selector").filter(|value| value.is_object()), object.get("recovery"))
        && command_recovery_selectors(recovery).and_then(|selectors| selectors.first())
            == Some(selector)
    {
        object.shift_remove("recovery_selector");
    }
    compact_command_artifact_aliases(object);
    compact_command_log_aliases(raw, object);
}

/// Keep each root's created executable and prepared shell startup. Unobserved,
/// dropped or unresolved launches, unresolved search roots and native job
/// evidence keep the complete receipt; the script value is unchanged.
pub fn routine_launch_receipt(receipt: &Value) -> Option<Value> {
    let receipt = receipt.as_object()?;
    if !receipt.get("unobserved_launch_environment")?.is_null()
        || receipt.get("dropped_details")?.as_u64()? != 0
    {
        return None;
    }
    let roots = receipt.get("roots")?.as_array()?;
    if roots.is_empty() {
        return None;
    }
    let mut compact = Vec::with_capacity(roots.len());
    for root in roots {
        if !root.get("descendant_cleanup_observation").is_none_or(Value::is_null) {
            // Native job evidence is not routine launch metadata. Keep the
            // full receipt with its root identity and independent reap result.
            return None;
        }
        let executable = root.get("resolved_executable")?.as_str()?;
        let environment = root.get("environment")?.as_object()?;
        if environment
            .get("search_roots")
            .and_then(Value::as_array)
            .is_some_and(|roots| roots.iter().any(|root| !root["error"].is_null()))
        {
            return None;
        }
        let mut entry = serde_json::Map::from_iter([(
            "resolved_executable".to_string(),
            Value::from(executable),
        )]);
        if let Some(shell) = environment.get("shell").filter(|shell| !shell.is_null()) {
            entry.insert("shell".into(), shell.clone());
        }
        compact.push(Value::Object(entry));
    }
    Some(serde_json::json!({
        "roots": compact,
        "compact": COMPACT_ROOTS,
    }))
}

pub(super) fn command_recovery_selectors(recovery: &Value) -> Option<&[Value]> {
    if recovery["tool"] != "read_tool_output"
        || recovery.pointer("/arguments/artifact_id").and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return None;
    }
    let selectors = recovery.pointer("/arguments/selectors")?.as_array()?;
    (!selectors.is_empty() && selectors.iter().all(|selector| match selector["kind"].as_str() {
        Some("bytes") => matches!(exact_byte_selector_key(selector), Some((start, end)) if start < end),
        Some("lines") => matches!(
            (selector["start"].as_u64(), selector["end"].as_u64()),
            (Some(start), Some(end)) if start > 0 && start <= end
        ),
        _ => false,
    })).then_some(selectors.as_slice())
}

/// Whole-command display can share an exact copy of the drained log and
/// duplicate recovery calls. Scripts keep the separate streams and receipts.
fn compact_command_log_aliases(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    if raw["output_drained"] == true
        && raw["retained_output_complete"] == true
        && raw["output_reduced"] != true
        && printed.get("output").and_then(Value::as_str).is_some()
        && printed.get("retained_output") == printed.get("output")
    {
        printed.shift_remove("retained_output");
    }
    let repeated_recovery = printed.get("recovery").is_some_and(|recovery| {
        command_recovery_selectors(recovery).is_some()
            && printed.get("output_reference").is_some_and(|reference| {
                available_capture(reference) && reference.get("recovery") == Some(recovery)
            })
    });
    if repeated_recovery
        && let Some(reference) = printed.get_mut("output_reference").and_then(Value::as_object_mut)
    {
        reference.shift_remove("recovery");
    }
}

pub(super) fn compact_command_artifact_aliases(printed: &mut serde_json::Map<String, Value>) {
    let Some(reference) = printed.get("output_reference") else {
        return;
    };
    // Keep exact-range and bounded-tail recovery recipes independently.
    if !available_capture(reference) {
        return;
    }
    let repeated_id = reference["artifact_id"].as_str().is_some_and(|id| {
        !id.is_empty() && printed.get("raw_output_artifact_id").and_then(Value::as_str) == Some(id)
    });
    if !repeated_id {
        return;
    }
    let repeated_size = reference["retained_bytes"].as_u64().is_some_and(|bytes| {
        printed.get("raw_output_artifact_bytes").and_then(Value::as_u64) == Some(bytes)
    });
    printed.shift_remove("raw_output_artifact_id");
    if repeated_size {
        printed.shift_remove("raw_output_artifact_bytes");
    }
}

/// Remove only complete CSI SGR color sequences. Unknown controls and partial
/// sequences are evidence, not formatting, and stay visible.
fn strip_command_sgr(output: &str) -> Option<String> {
    let bytes = output.as_bytes();
    let mut normalized = String::new();
    let mut last = 0;
    let mut cursor = 0;
    while cursor + 2 < bytes.len() {
        if bytes[cursor] != 0x1b || bytes[cursor + 1] != b'[' {
            cursor += 1;
            continue;
        }
        let mut end = cursor + 2;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || matches!(bytes[end], b';' | b':')) {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'm' {
            normalized.push_str(&output[last..cursor]);
            last = end + 1;
            cursor = last;
        } else {
            cursor += 1;
        }
    }
    if last == 0 {
        return None;
    }
    normalized.push_str(&output[last..]);
    Some(normalized)
}

/// A complete merged display does not by itself identify its nonempty pipes.
/// Name them without implying any particular ordering of interleaved bytes.
pub(in crate::output_projection) fn pipe_origin(raw: &Value, printed: &mut Map<String, Value>) {
    if crate::output_projection::commands::exited_without_handle(raw)
        && raw["exit_code"].is_number()
        && raw["process_exited"] == true
        && raw["output_drained"] == true
        && raw["output_complete"] == true
        && raw["output_reduced"] == false
        && raw["streams_complete"] == true
        && raw["stream_chunks_complete"] == true
        && raw["output_decoding_notice"].is_null()
        && raw["stderr"].as_str().is_some_and(|s| !s.is_empty())
        && raw["output"].as_str().is_some_and(|s| !s.is_empty())
        && printed.get("output") == Some(&raw["output"])
        && !printed.contains_key("stderr")
        && !printed.contains_key("nonempty_pipes")
        && let Some(stdout) = raw["stdout"].as_str()
    {
        let pipes = if stdout.is_empty() { "stderr" } else { "stdout+stderr" };
        printed.insert("nonempty_pipes".into(), Value::from(pipes));
    }
}
