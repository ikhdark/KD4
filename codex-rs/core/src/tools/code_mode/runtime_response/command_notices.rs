//! Owns the notices about nested commands that failed or stayed unverified.

use codex_code_mode::command_outcome::CommandOutcome;
use codex_code_mode::command_outcome::ExecutionState;
use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::command_state::copy_workspace_timeout;

pub(super) fn push_command_notices(
    observations: &[JsonValue],
    canonical_states: &[JsonValue],
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    for state in observations.iter().chain(canonical_states) {
        // A script printing only result.output must not hide a crashed or
        // unstarted command behind later successful output.
        let facts = CommandOutcome::from_receipt(state);
        if facts.closed() && !facts.failure
            && (facts.drained == Some(false) || facts.shutdown_pending()
                || (!facts.cancelled() && state["completion_recovered"] == true && state["success"].is_null()))
        {
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({"nested_command_unverified": {
                    "call_id": state["call_id"], "exit_code": state["exit_code"],
                    "completion_recovered": state["completion_recovered"],
                    "success": state["success"], "shutdown": facts.shutdown,
                    "output_drained": facts.drained,
                }}).to_string(),
            });
        } else if facts.failure
            || (facts.closed() && !facts.control_succeeded())
            || matches!(state["execution_state"].as_str().and_then(ExecutionState::from_wire),
                Some(ExecutionState::Unknown | ExecutionState::NotStarted))
        {
            let mut failure = serde_json::json!({
                "call_id": state["call_id"],
                "exit_code": state["exit_code"],
                "execution_state": state["execution_state"],
            });
            copy_workspace_timeout(state, &mut failure);
            if let Some(outcome) = facts.result {
                failure["outcome"] = outcome.as_str().into();
            }
            // The owner can reject a command independently of its exit status.
            if state["success"] == false && state["exit_code"] == 0 {
                failure["success"] = false.into();
            }
            // Never abbreviate an unknown or contradictory lifecycle fact.
            if !facts.exited {
                failure["process_exited"] = state["process_exited"].clone();
            }
            if let Some(error) = state.get("error").filter(|error| !error.is_null()) {
                failure["error"] = serde_json::json!(
                    error.as_str().map(|error| codex_utils_string::truncate_middle_chars(error, 1_024))
                );
            }
            // A script may emit only the combined display text, without
            // the exact per-pipe evidence collected by the command owner.
            if let Some(diagnostic) = state.get("mixed_search") {
                let mut summary = diagnostic.clone();
                if let Some(fields) = summary.as_object_mut() {
                    fields.remove("stdout_ref");
                }
                failure["mixed_search"] = summary;
                if let Some(id) = state.get("raw_output_artifact_id").filter(|id| id.is_string()) {
                    failure["raw_output_artifact_id"] = id.clone();
                }
            }
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({"nested_command_failure": failure}).to_string(),
            });
        }
    }
}
