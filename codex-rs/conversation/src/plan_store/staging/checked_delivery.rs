//! Owns when a checked final status also closes the request input.

use std::sync::Arc;

use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;

use super::super::PlanLineage;

pub(super) fn certify_checked_delivery(
    checked_delivery: bool,
    resolve: &mut Vec<String>,
    scope_inputs: Option<super::super::PlanScopeInputs>,
    lineage: &Arc<PlanLineage>,
    next: &UpdatePlanArgs,
) {
    if checked_delivery && !next.plan.is_empty() && !lineage.lineage_gap
        && lineage.requirements.len() == next.plan.len() + 1
        && next.plan.iter().all(|step| {
            let id = lineage.step_id(&step.step);
            step.status == StepStatus::Completed
                && lineage.step_requirements.get(&id).is_some_and(|ids| ids.as_slice() == [id.as_str()])
                && lineage.requirements.get(&id).is_some_and(|row|
                    row.text == step.step && row.source.is_none() && row.inventory.is_none()
                        && row.superseded_reason.is_none())
        })
        && let Some(inputs) = &scope_inputs
        && let [input] = inputs.initial_pins.as_slice()
        && let Some(source) = input.source.as_ref()
        && inputs.latest_source().as_ref() == Some(source)
        && let Ok(id) = PlanLineage::input_id(&input.text, source)
        && lineage.requirements.get(&id).is_some_and(|row|
            row.source.as_ref() == Some(source) && row.text == input.text
                && row.inventory.is_none() && row.superseded_reason.is_none())
    {
        resolve.push(id);
    }
}
