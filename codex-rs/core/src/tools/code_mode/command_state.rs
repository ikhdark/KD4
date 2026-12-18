//! Command liveness and the state shared by packet and history consumers.

use serde_json::Value as JsonValue;

/// Process exit is not output completion: a terminal command can still own a
/// drainable pipe and must keep its handle in rendering and history admission.
pub(crate) fn command_owns_work(state: &JsonValue) -> bool {
    state["session_id"].as_u64().is_some()
        && (state["process_exited"] != true || state["output_complete"] == false)
}

/// Exact command controls shared by code-mode and history pressure receipts.
pub(crate) fn command_result_state(result: &JsonValue) -> Option<JsonValue> {
    // Command capability comes from the registered runtime, not a public-name
    // whitelist. Legacy shell forwarding returns the unified owner's contract.
    result.get("process_exited")?;
    let mut state = serde_json::json!({});
    for key in [
        "error",
        "environment_receipt",
        "chunk_id",
        "session_id",
        "exit_code",
        "execution_state",
        "session_capabilities",
        "process_exited",
        "search_no_match",
        "outcome",
        "mixed_search",
        "quiet_success",
        "success",
        "pending_deferred_completions",
        "output_complete",
        "output_reduced",
        "streams_complete",
        "recovery_scope",
        "raw_output_artifact_id",
        "raw_output_artifact_bytes",
        "raw_output_artifact_error",
        "raw_output_artifact_retention_limit_hit",
        "raw_output_artifact_retention_limit_reason",
    ] {
        if let Some(value) = result.get(key) {
            state[key] = value.clone();
        }
    }
    if let Some(repair) = result["repair"].as_str().filter(|repair| !repair.is_empty()) {
        state["repair"] = codex_utils_string::truncate_middle_chars(repair, 2_048).into();
    }
    // A ceiling-limited log is only a prefix: keep the owner's omitted-byte
    // statement with the limit flag wherever just this state survives.
    if result["raw_output_artifact_retention_limit_reason"] == "per_command_log_ceiling"
        && let Some(reason) = result
            .pointer("/output_reference/missing_bytes_reason")
            .filter(|reason| reason.is_string())
    {
        state["missing_bytes_reason"] = reason.clone();
    }
    if let Some(session_id) = result.get("session_id").filter(|id| id.as_u64().is_some())
        && let Some(incarnation) = result
            .pointer("/session_capabilities/incarnation")
            .and_then(JsonValue::as_str)
    {
        state["continuation"] = serde_json::json!({
            "tool": "manage_process", "arguments": {"operation": "interact",
                "arguments": {"session_id": session_id, "incarnation": incarnation, "chars": ""}
            }
        });
    }
    if let Some(recovery) = result.get("recovery").filter(|value| value.is_object()) {
        state["recovery"] = recovery.clone();
    } else if let Some(artifact_id) = result.get("raw_output_artifact_id")
        && let Some(selector) = result.get("recovery_selector")
    {
        state["recovery"] = serde_json::json!({
            "tool": "read_tool_output", "arguments": {
                "artifact_id": artifact_id,
                "selectors": [selector]
            }
        });
    }
    Some(state)
}
