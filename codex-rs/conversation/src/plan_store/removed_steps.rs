//! Owns the rule that every unfinished step a replacement removes must be carried or withdrawn.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;

use crate::plan_store::PlanLineage;
use crate::plan_store::PlanStepArg;
use crate::plan_store::repair_rows::PlanRepairRows;
use crate::plan_store::repair_rows::quoted_step;

const ALREADY_CARRIED_HELP: &str =
    "omit it from continues. If it is still unresolved, use resolve once its work is complete. No changes were made.";
const CONTINUES_ID_HELP: &str =
    "use returned step_ids or unresolved orphan IDs from retained plan obligations. No changes were made.";
const KEPT_AND_WITHDRAWN: &str =
    "which the new plan still contains or continues. Leave it out of one of them; no changes were made.";
/// KDR recognizes this refusal by its opening words.
const REMOVED_STEPS_UNACCOUNTED: &str = concat!(
    "every unfinished step a plan revision removes must be carried forward or withdrawn; no changes were made. ",
    "Carry each ID via `continues` on its replacement step. ",
    "Only what the user no longer wants goes into `withdrawn` (root only), with the user's own words. ",
    "Compare with the latest plan result for omitted rows:",
);

pub(in crate::plan_store) fn account_for_removed_steps(
    previous: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    mapped: &HashSet<&str>,
    next: &[PlanStepArg],
    withdrawn: &[String],
) -> Result<(), String> {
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
            if !previous_by_id.contains_key(id.as_str())
                && lineage.orphan(id, mapped).is_none_or(|orphan| orphan.is_input(id))
            {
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
    let kept = |id: &str| {
        continued.contains(id)
            || previous_by_id.get(id).is_some_and(|item| retained.contains(item.step.as_str()))
    };
    if let Some(id) = withdrawn.iter().find(|id| kept(id)) {
        return Err(format!("withdrawn names {id}, {KEPT_AND_WITHDRAWN}"));
    }
    let mut unaccounted = PlanRepairRows::default();
    for (id, item) in previous_steps.iter().filter(|(id, item)| {
        item.status != StepStatus::Completed && !kept(id) && !withdrawn.contains(id)
    }) {
        unaccounted.push_lazy(|| serde_json::json!({"step_id": id, "step_preview": quoted_step(&item.step), "status": item.status}));
    }
    if !unaccounted.rows.is_empty() || unaccounted.omitted != 0 {
        return Err(format!(
            "{REMOVED_STEPS_UNACCOUNTED} {}",
            serde_json::json!(unaccounted)
        ));
    }
    Ok(())
}
