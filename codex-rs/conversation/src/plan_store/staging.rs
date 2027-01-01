//! Owns plan update validation and staging before durable publication.

mod accepted_inputs;
mod step_revisions;

use crate::plan_store::removed_steps::account_for_removed_steps;
use crate::plan_store::tool_request::replaces_steps;
use super::mapped_requirement_ids;
use super::same_steps;
use super::later_messages::is_closed;
use super::PlanStepArg;
use super::PlanStore;
use super::PlanToolArgs;
use super::PlanUpdateEffect;
use super::StagedPlanUpdate;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashSet;
use std::sync::Arc;
use accepted_inputs::retain_accepted_inputs;
use step_revisions::advance_step_revisions;
use crate::plan_store::step_graph::settle_steps;
use crate::plan_store::step_graph::AddedStep;
use crate::plan_store::step_graph::with_added_steps;
use crate::plan_store::step_graph::without_rows;

const ADDED_BY_INDEX: &str =
    "the checklist has other rows than the one you read, so an index in under or needs may name another step. Name them by ID from step_ids. No changes were made.";
const NO_PLAN_YET: &str = "there is no plan yet; create one with plan. No changes were made.";

impl PlanStore {
    /// Prepare an update without publishing the plan or its revision. Everything that the call
    /// gives is applied together: statuses, then added or replaced rows, then what was withdrawn.
    /// A call is never refused as stale: IDs name their rows for good, what a replacement leaves
    /// out stays open, and only a position needs to have been read in this checklist.
    pub async fn stage_tool(&self, args: PlanToolArgs) -> Result<StagedPlanUpdate<'_>, String> {
        args.validate_operation()?;
        let guard = self.current.lock().await;
        let anchor_input = guard.plan.is_none() || args.anchors_new_work(&guard);
        let PlanToolArgs {
            explanation,
            expected_revision,
            sampling_revision,
            mut plan,
            add,
            set: statuses,
            inventory,
            mut withdrawn,
            mut scope_inputs,
            anchor_work_input: _,
            ..
        } = args;
        let read = sampling_revision.map(|sampled| sampled.rows);
        let written_out = plan.as_ref().filter(|_| add.is_none())
            .map(|rows| rows.iter().map(|row| row.step.clone()).collect::<Vec<_>>());
        let rows_are_known = read.as_ref().is_some_and(|read| {
            Arc::ptr_eq(read, &guard.rows) || guard.rows_author.as_ref().is_some_and(|author| Arc::ptr_eq(read, author))
        })
            || expected_revision.is_some_and(|revision| guard.has_rows_of(&revision));
        if guard.plan.is_none() && plan.is_none() && add.is_none() && inventory.is_none() {
            return Err(NO_PLAN_YET.into());
        }
        if add.as_deref().is_some_and(AddedStep::any_by_index) && !rows_are_known && guard.plan.is_some() {
            return Err(ADDED_BY_INDEX.into());
        }
        let status_only = statuses.is_some() && add.is_none() && inventory.is_none();
        let (status_next, related) = match statuses {
            Some(statuses) => Some(Self::status_plan(
                &guard.plan, &guard.lineage, statuses, explanation.clone(), rows_are_known,
            )?),
            None => None,
        }.unzip();
        let mut current = guard.clone();
        let mut lineage = std::mem::take(&mut current.lineage);
        if let Some(related) = related {
            lineage = related;
        }
        let added = add.is_some();
        if let Some(add) = add {
            plan = Some(with_added_steps(status_next.as_ref().or(guard.plan.as_ref()), &lineage, add)?);
        }
        if let Some(work) = &mut withdrawn
            && let Some(rows) = status_next.as_ref().or(current.plan.as_ref())
        {
            work.step_ids.extend(lineage.open_sub_steps(
                &work.step_ids, &rows.plan, plan.as_deref().unwrap_or_default(),
            ));
        }
        let withdrawn_ids = withdrawn.as_ref().map_or(&[][..], |work| &work.step_ids);
        // Anchor a checklist to the authentic request, not to its summary.
        // A replacement can start new work after a plan persisted across turns;
        // what the old steps left open still has to be carried or withdrawn.
        if anchor_input && let Some(inputs) = &scope_inputs {
            if guard.plan.as_ref().is_some_and(|plan| !guard.lineage.has_open_work(plan)) {
                // New steps are not more work on the inputs of a finished plan.
                Arc::make_mut(&mut lineage).close_inputs();
            }
            retain_accepted_inputs(inputs, &mut lineage)?;
        }
        if let Some(inputs) = &mut scope_inputs {
            let order = Arc::make_mut(&mut current.withdrawal_order);
            for id in inputs.input_ids.drain(..) {
                order.observe_input(id);
            }
        }
        if let Some(inventory) = inventory {
            Arc::make_mut(&mut lineage).reconcile_inventory(inventory)?;
        }
        let plan = if added && let Some(rows) = plan {
            Some(without_rows(rows, |step| withdrawn_ids.contains(&lineage.step_id(step))))
        } else if plan.is_none() && withdrawn.is_some() {
            // The rows that stay are known here, so the caller need not repeat them.
            let rows = status_next.as_ref().or(current.plan.as_ref()).ok_or(NO_PLAN_YET)?;
            Some(rows.plan.iter()
                .filter(|row| !withdrawn_ids.contains(&lineage.step_id(&row.step)))
                .map(|row| PlanStepArg::kept(&row.step, row.status))
                .collect::<Vec<_>>())
        } else {
            plan
        };
        let next = if let Some(mut plan) = plan {
            let mut steps = HashSet::new();
            for item in &plan {
                codex_protocol::plan_tool::validate_plan_step(&item.step)?;
            }
            if plan.iter().any(|item| !steps.insert(item.step.as_str())) {
                return Err(
                    "plan steps must have distinct text so their stable IDs are unambiguous".into(),
                );
            }
            let structural = replaces_steps(current.plan.as_ref(), &plan) || withdrawn.is_some();
            let explanation = if structural {
                let mapped = mapped_requirement_ids(&lineage.step_requirements);
                account_for_removed_steps(current.plan.as_ref(), &lineage, &mapped, &mut plan, withdrawn_ids)?;
                let withdrawal = withdrawn.as_ref().map(|work| {
                    let rows = status_next.as_ref().or(current.plan.as_ref());
                    lineage.accept_withdrawal(work, rows, scope_inputs.as_ref(), &current.withdrawal_order)
                }).transpose()?;
                let lineage = Arc::make_mut(&mut lineage);
                lineage.revise(current.plan.as_ref(), &plan);
                match withdrawal {
                    Some(withdrawal) => Some(withdrawal.record(lineage, explanation)),
                    None => explanation,
                }
            } else {
                explanation
            };
            let previous = guard.plan.as_ref().map(|plan| (guard.lineage.as_ref(), plan));
            if lineage.relates_steps(&plan) {
                Arc::make_mut(&mut lineage).relate_steps(previous, &plan)?;
            }
            let mut next = UpdatePlanArgs {
                explanation,
                plan: plan.into_iter().map(|item| PlanItemArg {
                    step: item.step, status: item.status,
                }).collect(),
            };
            settle_steps(previous, &mut lineage, &mut next)?;
            next
        } else if let Some(next) = status_next {
            next
        } else {
            let mut next = current.plan.clone().unwrap_or(UpdatePlanArgs {
                explanation: None,
                plan: Vec::new(),
            });
            if explanation.is_some() {
                next.explanation = explanation;
            }
            next
        };
        if scope_inputs.is_some() && lineage.requirements.len() > guard.lineage.requirements.len() {
            Arc::make_mut(&mut current.withdrawal_order).observe_work(&lineage);
        }
        advance_step_revisions(&guard, &current, &mut lineage, &next)?;
        // Checklist equality does not imply graph equality: a retained pending
        // step can acquire a resolved requirement without changing any row.
        // Visible changes are normalized by commit; avoid aggregating twice.
        if current.plan.as_ref().is_some_and(|prior| prior.plan == next.plan)
            && guard.lineage != lineage
        {
            Arc::make_mut(&mut lineage).update_statuses(&next);
        }
        let lineage_changed = guard.lineage != lineage;
        if lineage_changed {
            current.derived = Default::default();
        }
        current.lineage = lineage;
        let mut update = Self::commit(&mut current, next);
        current.staged_author = read.filter(|_| {
            written_out.is_some_and(|steps| same_steps(&update.current.plan, steps.iter()))
        });
        // Inventory is a separate action and cannot change checklist statuses.
        // A block changes what a step can do, not which steps there are.
        if lineage_changed && update.effect.is_no_progress() {
            update.effect = if status_only && withdrawn.is_none() {
                PlanUpdateEffect::StatusOnly
            } else {
                PlanUpdateEffect::StructuralRevision
            };
        }
        let later_messages = if is_closed(&update.current, Some(&update.lineage)) {
            current.later_messages.take()
        } else {
            None
        };
        let mut staged = StagedPlanUpdate::new(guard, Some(current), update);
        staged.later_messages = later_messages;
        Ok(staged)
    }
}
