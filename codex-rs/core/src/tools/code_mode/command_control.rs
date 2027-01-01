//! Nested command lifecycle controls and model-visible recovery receipts.

mod visible_receipts;
pub(crate) use visible_receipts::RUNNING_COMMAND_SESSION_ID;

use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

use super::CodeModePacketReceipt;
use super::ExecContext;
use super::command_result_state;
use super::state_process_handle;
use crate::tools::code_mode::command_state::LATEST_OUTPUT_BYTES;
use crate::tools::code_mode::command_state::remember_latest_output;
pub(super) use crate::tools::code_mode::command_state::command_state_proven_success;
pub(super) use visible_receipts::command_control_receipts;

const COMMAND_SETTLEMENT_NOTICE: &str =
    "The command ended while this cell ran. This is its final result and replaces the earlier one; nothing was run again.";

pub(super) fn refresh_ready_command_states(exec: &ExecContext, packet: &mut CodeModePacketReceipt) {
    use codex_tools::ToolOutput;
    if exec.session.command_completion_requires_hook() {
        // A first terminal observation must run the original command's hook
        // through write_stdin's lifecycle. Ready-only projection cannot own it.
        return;
    }
    for state in &mut packet.command_states {
        let Some((process_id, incarnation)) = state_process_handle(state) else { continue; };
        let Some(result) = exec.session.services.unified_exec_manager.try_finish_for_packet(
            process_id, incarnation, exec.turn.model_info.truncation_policy.into(),
            Some(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS),
        ) else {
            if let Some(latest) = exec.session.services.unified_exec_manager
                .peek_latest_output(process_id, incarnation, LATEST_OUTPUT_BYTES)
            {
                remember_latest_output(state, &latest);
            }
            continue;
        };
        let result = result.code_mode_result(&ToolPayload::Function { arguments: "{}".into() });
        let Some(mut refreshed) = command_result_state(&result) else { continue; };
        // Completion proof may be fresh even though the script saw only a live
        // handle. New output still needs model attention before direct delivery.
        if result["output"].as_str().is_some_and(|output| !output.is_empty())
            || result["output_reduced"] == true
        {
            refreshed["unobserved_settlement_output"] = true.into();
        }
        for key in ["call_id", "tool", "polled_session_id", "pending_deferred_completions"] {
            if let Some(value) = state.get(key) { refreshed[key] = value.clone(); }
        }
        // Ready-only settlement has no handler preflight context of its own.
        if refreshed.get("repair").is_none()
            && let Some(repair) = state.get("repair")
        {
            refreshed["repair"] = repair.clone();
        }
        let command = codex_tools::ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME);
        packet.post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_command_settlement": {
                "call_id": state["call_id"], "polled_session_id": process_id,
                "result": codex_code_mode::printed_tool_result(&command, &result).unwrap_or(result),
                "notice": COMMAND_SETTLEMENT_NOTICE,
            }}).to_string(),
        });
        retain_observations(state, &mut refreshed);
        *state = refreshed;
    }
}

pub(super) fn retain_observations(previous: &mut JsonValue, next: &mut JsonValue) {
    let mut history = previous.as_object_mut()
        .and_then(|fields| fields.remove("prior_command_observations"))
        .unwrap_or_else(|| serde_json::json!([]));
    let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(previous);
    if facts.failure || (previous["output_reduced"] == true && previous["display_suppressed"] != true) {
        // The newer receipt owns liveness, not earlier per-call failures or
        // omitted byte ranges. Never advertise an obsolete continuation.
        if let Some(fields) = previous.as_object_mut() {
            for key in ["session_id", "session_capabilities", "continuation", "environment_receipt"] {
                fields.remove(key);
            }
        }
        if let Some(history) = history.as_array_mut() {
            history.push(previous.take());
        }
    }
    if history.as_array().is_some_and(|values| !values.is_empty()) {
        next["prior_command_observations"] = history;
    }
}
