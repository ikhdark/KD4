//! Owns what becomes of an unfinished step that a replacement leaves out: renamed, kept or withdrawn.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;

use crate::plan_store::PlanLineage;
use crate::plan_store::PlanStepArg;
use crate::plan_store::repair_rows::quoted_step;

const ALREADY_CARRIED_HELP: &str =
    "omit it from continues. It closes with that step. No changes were made.";
const CONTINUES_ID_HELP: &str =
    "use returned step_ids or unresolved orphan IDs from retained plan obligations. No changes were made.";
const KEPT_AND_WITHDRAWN: &str =
    "which the new plan still contains or continues. Leave it out of one of them; no changes were made.";
/// The share of common words from which a new row in place of a removed one is its rename. Steps
/// that differ in one name, such as two platforms, stay below it.
const SIMILAR_WORDS: f64 = 0.6;

/// Every unfinished step that a replacement leaves out either lives on under a similar new text or
/// stays in the checklist after the new rows. Only the user's withdrawal takes it out.
pub(in crate::plan_store) fn account_for_removed_steps(
    previous: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    mapped: &HashSet<&str>,
    next: &mut Vec<PlanStepArg>,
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
    for item in next.iter() {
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
    let left_out = previous_steps.iter()
        .filter(|(id, item)| item.status != StepStatus::Completed && !kept(id) && !withdrawn.contains(id))
        .map(|(id, item)| (id.clone(), item.step.clone()))
        .collect::<Vec<_>>();
    let known = previous_steps.iter().map(|(_, item)| item.step.clone()).collect::<HashSet<_>>();
    for (id, step) in left_out {
        let renamed = next.iter().enumerate()
            .filter(|(_, row)| {
                row.status != StepStatus::Completed && !known.contains(&row.step) && row.continues.is_empty()
            })
            .map(|(index, row)| (index, common_words(&step, &row.step)))
            .filter(|(_, common)| *common >= SIMILAR_WORDS)
            .max_by(|left, right| left.1.total_cmp(&right.1));
        match renamed {
            Some((index, _)) => next[index].continues.push(id),
            None => next.push(PlanStepArg::kept(&step, StepStatus::Pending)),
        }
    }
    // Older plans can hold open work that no row shows. It gets a row again.
    for (id, requirement) in &lineage.requirements {
        if requirement.inventory.is_some() || requirement.is_input(id) || withdrawn.contains(id)
            || lineage.orphan(id, mapped).is_none() || next.iter().any(|row| row.continues.contains(id))
        {
            continue;
        }
        match next.iter_mut().find(|row| row.step == requirement.text) {
            Some(row) => row.continues.push(id.clone()),
            None => next.push(PlanStepArg {
                continues: vec![id.clone()],
                ..PlanStepArg::kept(&requirement.text, StepStatus::Pending)
            }),
        }
    }
    Ok(())
}

/// The share of all words of two texts that both have.
fn common_words(left: &str, right: &str) -> f64 {
    let words = |text: &str| text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() > 2)
        .map(str::to_lowercase)
        .collect::<HashSet<_>>();
    let (left, right) = (words(left), words(right));
    let all = left.union(&right).count();
    if all == 0 { 0.0 } else { left.intersection(&right).count() as f64 / all as f64 }
}
