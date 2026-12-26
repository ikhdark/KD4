//! Owns the rule that every unfinished step a replacement removes must be carried or superseded.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;

use crate::plan_store::PlanLineage;
use crate::plan_store::PlanStepArg;
use crate::plan_store::SupersededStep;
use crate::plan_store::repair_rows::PlanRepairRows;
use crate::plan_store::repair_rows::quoted_step;

const ALREADY_CARRIED_HELP: &str =
    "omit it from continues. If it is still unresolved, use resolve once its work is complete. No changes were made.";
const CONTINUES_ID_HELP: &str =
    "use returned step_ids or unresolved orphan IDs from retained plan obligations. No changes were made.";
const ORPHAN_NEEDS_ONE_OUTCOME: &str =
    "an orphan must be continued or covered by exact native scope-reduction approval and superseded with one non-empty reason, not both; no changes were made";
const REMOVED_STEPS_UNACCOUNTED: &str = concat!(
    "every unfinished step a plan revision removes must be carried forward or superseded; no changes were made. ",
    "Carry each ID via `continues` on its replacement step unless the user explicitly approved retirement of that ID through request_user_input scope_reduction at the exact current revision. ",
    "List only approved IDs in `superseded` with a reason and cite the native approval. ",
    "Compare with the latest full_v1 plan receipt for omitted rows:",
);

pub(in crate::plan_store) fn account_for_removed_steps(
    previous: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    mapped: &HashSet<&str>,
    next: &[PlanStepArg],
    superseded: &[SupersededStep],
    explanation: Option<String>,
) -> Result<Option<String>, String> {
    let previous_steps = previous
        .into_iter()
        .flat_map(|plan| &plan.plan)
        .map(|item| (lineage.step_id(&item.step), item))
        .collect::<Vec<_>>();
    let previous_by_id = previous_steps
        .iter()
        .map(|(id, item)| (id.as_str(), *item))
        .collect::<HashMap<_, _>>();
    let retained = next
        .iter()
        .map(|item| item.step.as_str())
        .collect::<HashSet<_>>();
    let mut continued = HashSet::new();
    for item in next {
        for id in &item.continues {
            if lineage.requirements.get(id).is_some_and(|r| r.inventory.is_some()) {
                return Err(format!("inventory ID {id:?} cannot be carried by a checklist row; no changes were made"));
            }
            if !previous_by_id.contains_key(id.as_str()) && lineage.orphan(id, mapped).is_none() {
                if let Some((carrier, _)) = lineage.step_requirements.iter()
                    .find(|(_, requirements)| requirements.contains(id))
                {
                    let step = previous_by_id.get(carrier.as_str())
                        .map(|item| format!(" {}", quoted_step(&item.step))).unwrap_or_default();
                    return Err(format!(
                        "step {} continues {id}, which step {carrier}{step} already carries; {ALREADY_CARRIED_HELP}",
                        quoted_step(&item.step)
                    ));
                }
                return Err(format!(
                    "step {} continues unknown step or unresolved orphan ID {id}; {CONTINUES_ID_HELP}",
                    quoted_step(&item.step)
                ));
            }
            continued.insert(id.as_str());
        }
    }
    let retirement = |step: &str, reason: &str| {
        format!("Scope retirement proposal {}: {reason}", quoted_step(step))
    };
    let mut dropped = HashSet::new();
    let mut records = Vec::new();
    for entry in superseded {
        if let Some(orphan) = lineage.orphan(&entry.step_id, mapped) {
            let reason = entry.reason.trim();
            if reason.is_empty()
                || !dropped.insert(entry.step_id.as_str())
                || continued.contains(entry.step_id.as_str())
            {
                return Err(ORPHAN_NEEDS_ONE_OUTCOME.into());
            }
            records.push(retirement(&orphan.text, reason));
            continue;
        }
        let Some(original) = previous_by_id.get(entry.step_id.as_str()) else {
            return Err(format!(
                "superseded names unknown step ID {}; no changes were made",
                entry.step_id
            ));
        };
        if original.status == StepStatus::Completed || retained.contains(original.step.as_str()) {
            return Err(format!(
                "superseded applies only to unfinished steps this revision removes, not {}; no changes were made",
                quoted_step(&original.step)
            ));
        }
        let reason = entry.reason.trim();
        if reason.is_empty() || !dropped.insert(entry.step_id.as_str()) {
            return Err(format!(
                "each superseded step needs exactly one non-empty reason; check {}. No changes were made.",
                entry.step_id
            ));
        }
        records.push(retirement(&original.step, reason));
    }
    let mut unaccounted = PlanRepairRows::default();
    for (id, item) in previous_steps.iter().filter(|(id, item)| {
        item.status != StepStatus::Completed
            && !retained.contains(item.step.as_str())
            && !continued.contains(id.as_str())
            && !dropped.contains(id.as_str())
    }) {
        unaccounted.push_lazy(|| serde_json::json!({"step_id": id, "step_preview": quoted_step(&item.step), "status": item.status}));
    }
    if !unaccounted.rows.is_empty() || unaccounted.omitted != 0 {
        return Err(format!(
            "{REMOVED_STEPS_UNACCOUNTED} {}",
            serde_json::json!(unaccounted)
        ));
    }
    if records.is_empty() {
        return Ok(explanation);
    }
    let mut stored = explanation
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    for record in records {
        if !stored.is_empty() {
            stored.push('\n');
        }
        stored.push_str(&record);
    }
    Ok(Some(stored))
}
