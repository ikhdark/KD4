//! Status edits of existing checklist rows, including the rule that at most one step is in progress.

use super::PlanLineage;
use super::PlanStatusUpdate;
use super::PlanStore;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashSet;
use std::sync::Arc;
use crate::plan_store::step_graph::settle_steps;
use crate::plan_store::repair_rows::quoted_step;
use crate::plan_store::repair_rows::PlanRepairRows;

const ONE_STEP_IN_PROGRESS: &str =
    "Keep exactly one and mark every other in_progress step completed if finished or pending if unfinished. Check the submitted plan for omitted rows:";
pub(super) const STEP_REVISIONS_EXHAUSTED: &str = "plan step revision exhausted";
const REVISION_NEEDED: &str =
    "Send the current revision as expected_revision. No changes were made.";
const STEP_ID_HELP: &str = "use a full ID or a unique prefix of at least 8 characters.";
const ONE_STEP_IN_PROGRESS_UPDATE: &str =
    "In the corrected call, mark each other step completed only if finished or pending to pause it. Consult the latest plan receipt and the submitted set for omitted rows.";

const IN_PROGRESS_CONFLICT: &str =
    "update_plan permits at most one in_progress step at a time; no changes were made.";

/// For related steps only after they were settled: a step with sub-steps is never in progress itself.
pub(super) fn one_step_in_progress<'a>(
    rows: impl Iterator<Item = (&'a String, StepStatus)> + Clone,
) -> Result<(), String> {
    let active = || rows.clone().enumerate().filter(|(_, (_, status))| *status == StepStatus::InProgress);
    if active().take(2).count() < 2 {
        return Ok(());
    }
    let mut repair = PlanRepairRows::default();
    for (index, (step, _)) in active() {
        repair.push_lazy(|| serde_json::json!({"index": index, "step_preview": quoted_step(step)}));
    }
    Err(format!(
        "{IN_PROGRESS_CONFLICT} {ONE_STEP_IN_PROGRESS} {}",
        serde_json::json!(repair)
    ))
}

impl PlanStore {
    pub(super) fn status_plan(
        current: &Option<UpdatePlanArgs>,
        lineage: &Arc<PlanLineage>,
        updates: Vec<PlanStatusUpdate>,
        explanation: Option<String>,
        revision_checked: bool,
        revision: &str,
    ) -> Result<(UpdatePlanArgs, Arc<PlanLineage>), String> {
        let mut related = Arc::clone(lineage);
        let current = current.as_ref().ok_or("create a plan before updating statuses")?;
        let mut next = current.clone();
        if updates.is_empty() {
            return Err("set must contain at least one status update".to_string());
        }
        // Positions change when the plan is revised; only a checked revision
        // or a sampling fence that saw nothing but its own status updates
        // proves an index refers to the plan the caller read.
        if !revision_checked && updates.iter().any(|update| update.index.is_some()) {
            return Err(format!(
                "the plan changed since this sampling step began, so an index may name another step; current revision is {revision}. {REVISION_NEEDED}"
            ));
        }
        let mut seen = HashSet::new();
        let mut activated = HashSet::new();
        let mut by_step_id = false;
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
            by_step_id |= update.step_id.is_some();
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
                            "unknown, too short, or ambiguous plan step ID {}; {STEP_ID_HELP} No changes were made. Current repair rows at revision {revision} (consult the latest plan receipt for omitted rows): {}",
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
            // A step that never changed cannot have been read in another state.
            if !revision_checked && lineage.step_changed(&id) && item.status != update.status {
                return Err(format!(
                    "the plan changed since this sampling step began and step {id} is not in its first state; current revision is {revision}. {REVISION_NEEDED}"
                ));
            }
            if update.status == StepStatus::InProgress {
                activated.insert(index);
            }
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
        if next.plan.iter().filter(|item| item.status == StepStatus::InProgress).take(2).count() > 1 {
            // Never infer that the earlier step finished: completion is the
            // caller's claim. Name the conflict and how to repair it instead.
            return Err(in_progress_conflict(&next, lineage, &activated, by_step_id, revision));
        }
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

/// Explains a status update that would leave several steps `in_progress`.
fn in_progress_conflict(
    plan: &UpdatePlanArgs,
    lineage: &PlanLineage,
    activated: &HashSet<usize>,
    by_step_id: bool,
    revision: &str,
) -> String {
    let active = || plan.plan.iter().enumerate()
        .filter(|(_, item)| item.status == StepStatus::InProgress);
    let keep = active().find(|(index, _)| activated.contains(index))
        .or_else(|| active().next());
    let mut repair = PlanRepairRows::default();
    let mut push = |index: usize, item: &PlanItemArg, status: StepStatus| repair.push_lazy(|| {
        let id = lineage.step_id(&item.step);
        let address = if by_step_id {
            serde_json::json!({"step_id": id, "status": status})
        } else {
            serde_json::json!({"index": index, "status": status})
        };
        serde_json::json!({
            "index": index, "step_id": id,
            "step_preview": quoted_step(&item.step), "set_by_this_call": activated.contains(&index),
            "suggested_update": address,
        })
    });
    // Show the proposed kept row and the previously active rows first.
    if let Some((index, item)) = keep {
        push(index, item, StepStatus::InProgress);
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && !activated.contains(index))
    {
        push(index, item, StepStatus::Pending);
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && activated.contains(index))
    {
        push(index, item, StepStatus::Pending);
    }
    format!(
        "{IN_PROGRESS_CONFLICT} {ONE_STEP_IN_PROGRESS_UPDATE} Repair rows at revision {revision}: {}",
        serde_json::json!(repair)
    )
}
