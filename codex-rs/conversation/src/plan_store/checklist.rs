//! Status edits of existing checklist rows. Several can be in progress, as several pieces of work are.

use super::PlanLineage;
use super::PlanStatusUpdate;
use super::PlanStore;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashSet;
use std::sync::Arc;
use crate::plan_store::step_graph::settle_steps;
use crate::plan_store::repair_rows::quoted_step;
use crate::plan_store::repair_rows::PlanRepairRows;

pub(super) const STEP_REVISIONS_EXHAUSTED: &str = "plan step revision exhausted";
const STEP_ID_HELP: &str = "use a full ID or a unique prefix of at least 8 characters.";
const ROWS_MOVED: &str =
    "the checklist has other rows than the one you read, so an index may name another step. Name the steps by step_id. No changes were made.";

impl PlanStore {
    pub(super) fn status_plan(
        current: &Option<UpdatePlanArgs>,
        lineage: &Arc<PlanLineage>,
        updates: Vec<PlanStatusUpdate>,
        explanation: Option<String>,
        rows_are_known: bool,
    ) -> Result<(UpdatePlanArgs, Arc<PlanLineage>), String> {
        let mut related = Arc::clone(lineage);
        let current = current.as_ref().ok_or("create a plan before updating statuses")?;
        let mut next = current.clone();
        if updates.is_empty() {
            return Err("set must contain at least one status update".to_string());
        }
        // A position means the row that the caller read there. An ID names its step for good.
        if !rows_are_known && updates.iter().any(|update| update.index.is_some()) {
            let mut rows = PlanRepairRows::default();
            for (index, item) in next.plan.iter().enumerate() {
                rows.push_lazy(|| serde_json::json!({
                    "index": index, "step_id": lineage.step_id(&item.step), "step_preview": quoted_step(&item.step),
                    "status": item.status,
                }));
            }
            return Err(format!("{ROWS_MOVED} Current rows: {}", serde_json::json!(rows)));
        }
        let mut seen = HashSet::new();
        // A single ID lookup is already one scan. In a batch, resolve and sort
        // identities once so every exact or abbreviated lookup reuses them.
        let step_index = (updates.iter().filter(|update| update.step_id.is_some()).take(2).count() == 2)
            .then(|| {
                let mut steps = next.plan.iter().enumerate()
                    .map(|(index, step)| (lineage.step_id(&step.step), index))
                    .collect::<Vec<_>>();
                steps.sort_unstable();
                steps
            });
        for update in updates {
            let index = match (update.index, update.step_id.as_deref()) {
                (Some(index), None) => index,
                (None, Some(id)) => {
                    let matches_id = |current_id: &str| step_id_matches(current_id, id);
                    let matches = if let Some(steps) = &step_index {
                        let start = steps.partition_point(|(current_id, _)| current_id.as_str() < id);
                        steps[start..].iter()
                            .take_while(|(current_id, _)| matches_id(current_id))
                            .map(|(_, index)| *index)
                            .take(2).collect::<Vec<_>>()
                    } else {
                        next.plan.iter().enumerate()
                            .filter(|(_, item)| matches_id(&lineage.step_id(&item.step)))
                            .map(|(index, _)| index)
                            .take(2).collect()
                    };
                    if matches.len() != 1 {
                        let mut repair = PlanRepairRows::default();
                        for (index, item) in next.plan.iter().enumerate() {
                            let current_id = lineage.step_id(&item.step);
                            if matches.is_empty() || matches_id(&current_id) {
                                repair.push_lazy(|| serde_json::json!({
                                    "index": index, "step_id": current_id, "step_preview": quoted_step(&item.step),
                                    "status": current.plan[index].status,
                                }));
                            }
                        }
                        return Err(format!(
                            "unknown, too short, or ambiguous plan step ID {}; {STEP_ID_HELP} No changes were made. Current rows: {}",
                            quoted_step(id), serde_json::json!(repair)
                        ));
                    }
                    matches[0]
                }
                _ => return Err("provide exactly one of index or step_id per status update".into()),
            };
            if !seen.insert(index) {
                return Err(format!("duplicate plan index {index}"));
            }
            let item = next
                .plan
                .get_mut(index)
                .ok_or_else(|| format!("plan index {index} is out of range"))?;
            let id = lineage.step_id(&item.step);
            item.status = update.status;
            if update.blocked.is_some() {
                // A block that is reported again is news: it still stands.
                let version = lineage.step_revisions.get(&id).copied().unwrap_or_default();
                Arc::make_mut(&mut related).step_revisions
                    .insert(id.clone(), version.checked_add(1).ok_or(STEP_REVISIONS_EXHAUSTED)?);
            }
            if update.blocked.is_some() || !related.step_details.is_empty() {
                Arc::make_mut(&mut related)
                    .set_block(&id, update.blocked, update.status == StepStatus::InProgress);
            }
        }
        settle_steps(Some((lineage, current)), &mut related, &mut next)?;
        if explanation.is_some() {
            next.explanation = explanation;
        }
        Ok((next, related))
    }
}

/// Whether a requested step ID, possibly abbreviated, can address this step.
pub(super) fn step_id_matches(current: &str, requested: &str) -> bool {
    current == requested || (requested.len() >= 8 && current.starts_with(requested))
}
