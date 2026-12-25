//! Owns the next step offered after a failed cell.

use std::collections::BTreeSet;

use serde_json::Value as JsonValue;

use crate::session::resume_inventory;
use crate::tools::code_mode::command_state::command_owns_work;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum NestedEffects {
    None,
    Possible,
}

/// What the host can prove about a failed cell.
pub(super) struct FailedCell {
    pub(super) execution_unknown: bool,
    pub(super) observed_terminal_result: bool,
    pub(super) script_failed: bool,
    pub(super) store_commit_failed: bool,
    pub(super) no_nested_calls: bool,
    pub(super) all_nested_calls_without_effects: bool,
}

pub(super) fn next_step_after_failure(
    cell: FailedCell,
    continuation_owner_key: &str,
    command_states: &[JsonValue],
    process_handles: &BTreeSet<(u32, uuid::Uuid)>,
) -> (JsonValue, &'static str) {
    let FailedCell {
        execution_unknown, observed_terminal_result, script_failed, store_commit_failed,
        no_nested_calls, all_nested_calls_without_effects,
    } = cell;
    // A failed host observation cannot prove the absence of nested effects.
    // Store-commit failures keep their own, more restrictive recovery receipt.
    let failed_before_any_call = !execution_unknown
        && no_nested_calls
        && script_failed
        && !store_commit_failed;
    let without_nested_effects = observed_terminal_result
        && !no_nested_calls
        && all_nested_calls_without_effects
        && !store_commit_failed;
    if failed_before_any_call {
        (serde_json::json!({
            "nested_effects": NestedEffects::None,
            "next_action": "correct_script_then_resubmit_only_intended_work",
        }), "No nested calls started. Correct the script and resubmit only the intended work.")
    } else if without_nested_effects {
        (serde_json::json!({
            "nested_effects": NestedEffects::None,
            "next_action": "address_failure_and_continue_only_needed_work",
        }), "Nested calls had no external effects. Address the reported failure only if needed; reuse successful results.")
    } else {
        let mut recovery = serde_json::json!({
            "nested_effects": NestedEffects::Possible,
            "retry_safe": false,
            "next_action": "inspect_retained_results_and_resume_only_unresolved_work",
            "inspect": resume_inventory::inspection(serde_json::json!({"parent_cell_id": continuation_owner_key})),
        });
        resume_inventory::include_session_inspections(&mut recovery, command_states.iter()
            .filter(|state| command_owns_work(state))
            .filter_map(|state| u32::try_from(state["session_id"].as_u64()?).ok())
            .chain(process_handles.iter().map(|&(id, _)| id)));
        (recovery, "Inspect retained results and live handles. Resume only unresolved or failed work; preserve successes and never replay the cell.")
    }
}

pub(super) fn append_failure_guidance(diagnostic: &mut Option<String>, recovery: &JsonValue, guidance: &str) {
    let diagnostic = diagnostic.get_or_insert_with(String::new);
    if !diagnostic.is_empty() {
        diagnostic.push_str("\n\n");
    }
    diagnostic.push_str(guidance);
    diagnostic.push_str(" Failure grants no benchmark rerun or scope expansion. Honor the latest user pause or stop.");
    // Keep the same actionable control in the canonical cell output.
    diagnostic.push_str(&format!("\n{{\"cell_failure_recovery\":{recovery}}}"));
}
