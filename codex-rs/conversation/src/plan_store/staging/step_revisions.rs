//! Owns the version of each changed checklist step.

use std::collections::HashMap;
use std::sync::Arc;

use codex_protocol::plan_tool::UpdatePlanArgs;

use super::super::PlanLineage;
use crate::plan_store::checklist::STEP_REVISIONS_EXHAUSTED;

pub(super) fn advance_step_revisions(
    guard: &tokio::sync::MutexGuard<'_, super::super::PlanState>,
    current: &super::super::PlanState,
    lineage: &mut Arc<PlanLineage>,
    next: &UpdatePlanArgs,
) -> Result<(), String> {
    if let Some(previous) = &current.plan {
        let previous_steps = previous
            .plan
            .iter()
            .map(|step| (guard.lineage.step_id(&step.step), step))
            .collect::<HashMap<_, _>>();
        for step in &next.plan {
            let id = lineage.step_id(&step.step);
            if previous_steps.get(&id).is_some_and(|old| {
                *old != step
                    || guard.lineage.step_requirements.get(&id)
                        != lineage.step_requirements.get(&id)
                    || guard.lineage.step_details.get(&id) != lineage.step_details.get(&id)
            }) {
                let version = guard
                    .lineage
                    .step_revisions
                    .get(&id)
                    .copied()
                    .unwrap_or_default();
                Arc::make_mut(lineage).step_revisions.insert(
                    id,
                    version
                        .checked_add(1)
                        .ok_or(STEP_REVISIONS_EXHAUSTED)?,
                );
            }
        }
    }
    Ok(())
}
