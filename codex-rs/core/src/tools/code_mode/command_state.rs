//! Command liveness and the state shared by packet and history consumers.

use codex_tool_artifacts::RetentionLimitReason;
use serde_json::Value as JsonValue;

/// Process exit is not output completion: a terminal command can still own a
/// drainable pipe and must keep its handle in rendering and history admission.
pub(crate) fn command_owns_work(state: &JsonValue) -> bool {
    state["session_id"].as_u64().is_some()
        && (state["process_exited"] != true || state["output_complete"] == false)
}

impl super::CodeModeService {
    pub(crate) const NESTED_PROCESS_IDENTITIES: &str = "nested_process_identities";

    // A failed interaction may have no command state. Capture its native
    // collection identities before any callback wait, preview or artifact spill.
    pub(super) fn record_process_handles(
        &self,
        cell_id: &codex_code_mode::CellId,
        failure: &codex_protocol::tool_failure::ToolFailure,
    ) {
        if failure.live_operations.is_empty() {
            return;
        }
        let handles = failure.live_operations.iter().filter_map(|operation| {
            let args = operation.process_interaction_arguments()?;
            let (id, incarnation) = crate::tools::operation_history::process_handle(args)?;
            let collection = codex_protocol::tool_failure::ToolOperationHandle::process_collection(id, incarnation);
            (operation == &collection).then_some((id, incarnation))
        });
        if let Some(metrics) = self.lock_packets().metrics_mut(cell_id.as_str()) {
            metrics.process_handles.extend(handles);
        }
    }
}

/// The gate owns the wait and bounded holder snapshot. Never infer them
/// from the human-readable output, which is arbitrary data on other paths.
pub(super) fn copy_workspace_timeout(source: &JsonValue, target: &mut JsonValue) {
    if source["kind"] == crate::tools::parallel::WORKSPACE_GATE_TIMEOUT_KIND
        && source["did_run"] == false
        && source["execution_state"] == codex_code_mode::command_outcome::ExecutionState::NotStarted.as_str()
    {
        for key in ["kind", "did_run", "wait_ms", "holder_count", "holder_call_ids"] {
            if let Some(value) = source.get(key) {
                target[key] = value.clone();
            }
        }
    }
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
        "continuation",
        "shutdown",
        "process_exited",
        "output_drained",
        "completion_recovered",
        "tool_failure",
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
    copy_workspace_timeout(result, &mut state);
    if result["output_reduced"] == true {
        // Retained length alone can be a live prefix. Keep the capture facts
        // bound to this artifact; its default tail is not the gap recipe.
        let reference = &result["output_reference"];
        if result["raw_output_artifact_id"].is_string()
            && reference["artifact_id"] == result["raw_output_artifact_id"]
        {
            for key in ["artifact_id", "retained_bytes", "capture_complete", "retrieval_availability", "missing_bytes"] {
                if let Some(value) = reference.get(key) {
                    state["output_reference"][key] = value.clone();
                }
            }
        }
        if let Some(complete) = result["retained_artifact_complete"].as_bool() {
            state["retained_artifact_complete"] = complete.into();
        }
    }
    if let Some(repair) = result["repair"].as_str().filter(|repair| !repair.is_empty()) {
        state["repair"] = codex_utils_string::truncate_middle_chars(repair, 2_048).into();
    }
    // A ceiling-limited log is only a prefix: keep the owner's omitted-byte
    // statement with the limit flag wherever just this state survives.
    if result["raw_output_artifact_retention_limit_reason"] == RetentionLimitReason::PerCommandLogCeiling.as_str()
        && let Some(reason) = result
            .pointer("/output_reference/missing_bytes_reason")
            .filter(|reason| reason.is_string())
    {
        state["missing_bytes_reason"] = reason.clone();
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
