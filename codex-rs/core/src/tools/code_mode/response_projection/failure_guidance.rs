//! Owns the next step offered after a failed cell.

use std::collections::BTreeSet;

use serde_json::Value as JsonValue;

use crate::session::resume_inventory;
use crate::tools::code_mode::command_state::command_owns_work;
use crate::tools::code_mode::runtime_response::effects_found::EffectsFound;
use crate::tools::code_mode::runtime_response::operation_status::Recovery;
use super::store_commit;

const OPERATION_EVIDENCE: &str = "nested_result_recovery_directory: matching call_id, outcome";

const NO_CALL_STARTED: &str = "No nested call started.";
const NO_EFFECTS: &str = "Nested calls had no external effects.";
const POSSIBLE_EFFECTS: &str = "Some nested calls may have taken effect; resume only what is missing.";
const EFFECTS_BEFORE_CHECK: &str = "Already ran before this check, so do not replay: ";
const REUSE_RESULTS: &str = "Use the recorded results by call_id. Do not replay the cell.";

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum NestedEffects {
    None,
    Reported,
    Possible,
}

/// What the host can prove about a failed cell.
pub(super) struct FailedCell {
    pub(super) execution_unknown: bool,
    pub(super) observed_terminal_result: bool,
    pub(super) script_failed: bool,
    pub(super) store_commit: Option<store_commit::Status>,
    pub(super) operations: Recovery,
    pub(super) effects_found: EffectsFound,
    pub(super) no_nested_calls: bool,
    pub(super) all_nested_calls_without_effects: bool,
    /// Set when only the script's own check failed: the names of the finished
    /// calls that may have changed something.
    pub(super) finished_before_check: Option<Vec<String>>,
}

/// "apply_patch, exec_command x2", in the order they first finished.
fn counted_names(names: &[String]) -> String {
    let mut counts = Vec::<(&str, usize)>::new();
    for name in names {
        match counts.iter_mut().find(|(seen, _)| seen == name) {
            Some((_, count)) => *count += 1,
            None => counts.push((name, 1)),
        }
    }
    counts
        .into_iter()
        .map(|(name, count)| if count == 1 { name.to_owned() } else { format!("{name} x{count}") })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn next_step_after_failure(
    cell: FailedCell,
    continuation_owner_key: &str,
    command_states: &[JsonValue],
    process_handles: &BTreeSet<(u32, uuid::Uuid)>,
) -> (JsonValue, String) {
    let FailedCell {
        execution_unknown, observed_terminal_result, script_failed, store_commit, operations, effects_found,
        no_nested_calls, all_nested_calls_without_effects, finished_before_check,
    } = cell;
    // Store rejection or uncertain durability never undoes a nested call.
    // Host observation failure cannot prove that no nested effect occurred.
    let failed_before_any_call = !execution_unknown && no_nested_calls && script_failed;
    let without_nested_effects = observed_terminal_result && !no_nested_calls
        && all_nested_calls_without_effects;
    let reported = observed_terminal_result && operations.all_reported
        && process_handles.is_empty() && !command_states.iter().any(command_owns_work);
    let (mut recovery, guidance) = if let Some(finished) = finished_before_check {
        if finished.is_empty() {
            let recovery = serde_json::json!({"nested_effects": NestedEffects::None});
            if store_commit.is_none() {
                return (recovery, String::new());
            }
            (recovery, NO_EFFECTS.to_owned())
        } else {
            (
                serde_json::json!({"nested_effects": if reported { NestedEffects::Reported } else { NestedEffects::Possible }, "retry_safe": false}),
                format!("{EFFECTS_BEFORE_CHECK}{}.", counted_names(&finished)),
            )
        }
    } else if failed_before_any_call {
        (serde_json::json!({"nested_effects": NestedEffects::None}), NO_CALL_STARTED.to_owned())
    } else if without_nested_effects {
        (serde_json::json!({"nested_effects": NestedEffects::None}), NO_EFFECTS.to_owned())
    } else if reported {
        (serde_json::json!({"nested_effects": NestedEffects::Reported}), REUSE_RESULTS.to_owned())
    } else {
        let mut recovery = serde_json::json!({
            "nested_effects": NestedEffects::Possible,
            "retry_safe": false,
        });
        // Every call that ended already shows its outcome.
        if execution_unknown || !effects_found.all_calls_ended {
            recovery["inspect"] = resume_inventory::inspection(serde_json::json!({"parent_cell_id": continuation_owner_key}));
        }
        effects_found.attach(&mut recovery);
        resume_inventory::include_session_inspections(&mut recovery, command_states.iter()
            .filter(|state| command_owns_work(state))
            .filter_map(|state| u32::try_from(state["session_id"].as_u64()?).ok())
            .chain(process_handles.iter().map(|&(id, _)| id)));
        (recovery, POSSIBLE_EFFECTS.to_owned())
    };
    if let Some(status) = store_commit {
        recovery["store_commit"] = serde_json::json!(status);
        recovery["retry_safe"] = false.into();
    }
    if !operations.rows.is_empty() {
        recovery["operations"] = JsonValue::Array(operations.rows);
        if operations.directory {
            recovery["evidence"] = OPERATION_EVIDENCE.into();
        }
        recovery["retry_safe"] = false.into();
        if operations.omitted > 0 {
            recovery["omitted_operations"] = operations.omitted.into();
        }
    }
    (recovery, guidance)
}

pub(super) fn append_failure_guidance(diagnostic: &mut Option<String>, recovery: &JsonValue, guidance: &str) {
    if guidance.is_empty() {
        return;
    }
    let diagnostic = diagnostic.get_or_insert_with(String::new);
    if !diagnostic.is_empty() {
        diagnostic.push_str("\n\n");
    }
    diagnostic.push_str(guidance);
    if recovery.as_object().is_some_and(|fields| fields.keys().any(|key| !matches!(key.as_str(), "nested_effects" | "retry_safe"))) {
        // Keep the same actionable control in the canonical cell output.
        diagnostic.push_str(&format!("\n{{\"cell_failure_recovery\":{recovery}}}"));
    }
}
