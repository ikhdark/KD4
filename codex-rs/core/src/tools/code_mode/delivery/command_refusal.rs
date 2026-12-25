//! Owns when a nested command blocks a final answer.

use codex_code_mode::command_outcome::CommandOutcome;
use serde_json::Value as JsonValue;

use super::DeliveryRefusal;

pub(super) fn refuse_for_commands(command_states: &[JsonValue]) -> Option<JsonValue> {
    let command_refusal = command_states.iter().find_map(|state| {
        // Absence of a running flag is not terminal proof. The command
        // owner must settle execution and deferred work affirmatively.
        let facts = CommandOutcome::from_receipt(state);
        let category = if state["unobserved_settlement_output"] == true {
            DeliveryRefusal::CommandOutputUnobserved
        } else if facts.pending {
            DeliveryRefusal::DeferredWorkPending
        } else if facts.closed() && facts.drained != Some(false) && facts.control_succeeded()
            && !state["prior_command_observations"].as_array().is_some_and(|observations|
                observations.iter().any(|prior| CommandOutcome::from_receipt(prior).failure))
        {
            return None;
        } else if state["execution_state"] == codex_code_mode::command_outcome::ExecutionState::Running.as_str()
            || state["session_id"].is_number()
        {
            DeliveryRefusal::CommandRunningOrDraining
        } else {
            DeliveryRefusal::CommandFailedOrUnverified
        };
        Some(serde_json::json!({"category":category, "session_id":state["session_id"],
            "execution_state":state["execution_state"], "exit_code":state["exit_code"]}))
    });
    command_refusal
}
