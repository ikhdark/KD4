//! Owns the next step offered after a failed cell.

use std::collections::BTreeSet;

use serde_json::Value as JsonValue;

use crate::session::resume_inventory;
use crate::tools::code_mode::command_state::command_owns_work;

const NO_CALL_STARTED: &str = "No nested call started.";
const NO_EFFECTS: &str = "Nested calls had no external effects.";
const POSSIBLE_EFFECTS: &str = "Some nested calls may have taken effect; inspect them and resume only what is missing.";
const EFFECTS_BEFORE_CHECK: &str = "Already ran before this check, so do not replay: ";
const UNCHANGED_AUTHORITY: &str = " Failure grants no benchmark rerun or scope expansion. Honor the latest user pause or stop.";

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
        execution_unknown, observed_terminal_result, script_failed, store_commit_failed,
        no_nested_calls, all_nested_calls_without_effects, finished_before_check,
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
    let unchanged = |step: &str| format!("{step}{UNCHANGED_AUTHORITY}");
    // A failed check leaves nothing uncertain: the script saw its calls succeed.
    if let Some(finished) = finished_before_check {
        if finished.is_empty() {
            return (serde_json::json!({"nested_effects": NestedEffects::None}), String::new());
        }
        (
            serde_json::json!({"nested_effects": NestedEffects::Possible, "retry_safe": false}),
            format!("{EFFECTS_BEFORE_CHECK}{}.", counted_names(&finished)),
        )
    } else if failed_before_any_call {
        (serde_json::json!({"nested_effects": NestedEffects::None}), unchanged(NO_CALL_STARTED))
    } else if without_nested_effects {
        (serde_json::json!({"nested_effects": NestedEffects::None}), unchanged(NO_EFFECTS))
    } else {
        let mut recovery = serde_json::json!({
            "nested_effects": NestedEffects::Possible,
            "retry_safe": false,
            "inspect": resume_inventory::inspection(serde_json::json!({"parent_cell_id": continuation_owner_key})),
        });
        resume_inventory::include_session_inspections(&mut recovery, command_states.iter()
            .filter(|state| command_owns_work(state))
            .filter_map(|state| u32::try_from(state["session_id"].as_u64()?).ok())
            .chain(process_handles.iter().map(|&(id, _)| id)));
        (recovery, unchanged(POSSIBLE_EFFECTS))
    }
}

/// Without possible effects the sentence says all there is.
fn needs_inspection(recovery: &JsonValue) -> bool {
    recovery.get("inspect").is_some()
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
    if needs_inspection(recovery) {
        // Keep the same actionable control in the canonical cell output.
        diagnostic.push_str(&format!("\n{{\"cell_failure_recovery\":{recovery}}}"));
    }
}
