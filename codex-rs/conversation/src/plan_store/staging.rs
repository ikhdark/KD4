//! Owns plan update validation and staging before durable publication.

mod accepted_inputs;
mod step_revisions;

use crate::plan_store::removed_steps::account_for_removed_steps;
use crate::plan_store::tool_request::replaces_steps;
use super::mapped_requirement_ids;
use super::PlanLineage;
use super::PlanStepArg;
use super::PlanStore;
use super::PlanStoreUpdate;
use super::PlanToolArgs;
use super::PlanUpdateEffect;
use super::StagedPlanUpdate;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashSet;
use std::sync::Arc;
use accepted_inputs::retain_accepted_inputs;
use step_revisions::advance_step_revisions;
use crate::plan_store::checklist::one_step_in_progress;
use crate::plan_store::step_graph::settle_steps;
use crate::plan_store::step_graph::with_added_steps;

const RESOLVE_NEEDS_REVISION: &str = "resolve-only requires the exact current expected_revision";
const REQUIREMENT_NEEDS_REVISION: &str =
    "resolving original requirements requires expected_revision when no unchanged sampling fence is available";
const INVENTORY_NEEDS_REVISION: &str =
    "inventory updates require expected_revision when the plan changed since sampling or no sampling fence is available";
const REPLACEMENT_NEEDS_REVISION: &str =
    "plan replacements require expected_revision when the plan changed since sampling or no sampling fence is available";
const NOTHING_TO_WITHDRAW: &str = "there is no plan to withdraw work from; no changes were made";
const REQUIREMENT_ID_HELP: &str =
    "use the current plan's unresolved requirement IDs, not checklist indices; no changes were made";
const LEAVE_UNRESOLVED_HELP: &str =
    "leave it unresolved until their work is complete; no changes were made";
const RESTORE_COVERAGE_HELP: &str =
    "restore its coverage before resolving it; no changes were made";

pub const DELEGATION_ROWS_NOT_RESOLVED: &str = "delegation rows are not settled by resolve. A follow-up settles through its own receipt; settle a spawned worker's row through inventory.dispositions.";

impl PlanStore {
    /// Prepare an update without publishing the plan or its revision.
    pub async fn stage_tool(&self, mut args: PlanToolArgs) -> Result<StagedPlanUpdate<'_>, String> {
        args.validate_operation()?;
        let resolve_only = args.primary_action_count() == 0 && args.withdrawn.is_none();
        let guard = self.current.lock().await;
        // In a flat checklist the rows alone decide it, whatever else is wrong with the call.
        if let Some(plan) = args.plan.as_ref().filter(|plan| !guard.lineage.relates_steps(plan)) {
            one_step_in_progress(plan.iter().map(|row| (&row.step, row.status)))?;
        }
        // The rest of the update is unambiguous without them; the receipt names them as still open.
        if args.resolve.iter().any(|id| !guard.lineage.is_delegation_row(id)) || !resolve_only {
            args.resolve.retain(|id| !guard.lineage.is_delegation_row(id));
        }
        // A revision is an opaque 64-hex identity the caller copies by hand.
        // A 16-character exact prefix still names one revision this owner
        // issued; do not refuse a truncated or mistyped tail as stale.
        if let Some(expected) = args.expected_revision.as_mut() {
            const IDENTIFYING_PREFIX: usize = 16;
            let current_revision = guard.revision();
            let known = expected.get(..IDENTIFYING_PREFIX)
                .filter(|prefix| prefix.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|prefix| {
                    std::iter::once(current_revision)
                        .chain(guard.delegation_predecessors.iter().map(String::as_str))
                        .find(|known| known.starts_with(prefix))
                });
            if let Some(known) = known
                && known != expected.as_str()
            {
                *expected = known.to_string();
            }
        }
        let anchor_input = guard.plan.is_none() || args.anchors_new_work(&guard);
        let closure = args.closure_fingerprint(&guard);
        let PlanToolArgs {
            explanation,
            expected_revision,
            sampling_revision,
            closure_scope: _,
            mut plan,
            add,
            set: statuses,
            inventory,
            mut withdrawn,
            resolve,
            mut scope_inputs,
            anchor_work_input: _,
        } = args;
        let revision = guard.revision().to_string();
        let unchanged_since_sampling = sampling_revision
            .as_ref()
            .is_some_and(|sampled| std::sync::Arc::ptr_eq(&sampled.state, &guard.derived));
        let status_only = statuses.is_some() && resolve.is_empty();
        let same_checklist_observation = status_only && sampling_revision.as_ref().is_some_and(
            |sampled| std::sync::Arc::ptr_eq(&sampled.checklist, &guard.checklist_observation),
        );
        // Status-only updates leave positions and step IDs where this sample
        // read them, so its own earlier ones do not make its later status
        // updates stale. Replacements and resolve keep the strict fence.
        let own_status_updates_only = sampling_revision
            .as_ref()
            .zip(guard.sampling_owner.as_ref())
            .is_some_and(|(sampled, owner)| std::sync::Arc::ptr_eq(&sampled.step, owner));
        let missing_revision =
            (plan.is_some() || add.is_some() || inventory.is_some())
                && guard.plan.is_some()
                && expected_revision.is_none()
                && !unchanged_since_sampling;
        // Host edits leave checklist rows intact. A predecessor may still
        // address disjoint inventory, but not overwrite a later settlement.
        // Structural replacements keep the strict fence.
        let delegation_only_since_expected = plan.is_none()
            && add.is_none()
            && expected_revision.as_ref().is_some_and(|expected| {
                let Some(index) = guard.delegation_predecessors.iter().position(|id| id == expected)
                    else { return false };
                // The oldest retained revision is pinned; intermediate revisions
                // may have been evicted from the bounded tail.
                let generation = if index == 0 { 0 } else {
                    guard.host_generation - (guard.delegation_predecessors.len() - index) as u64
                };
                inventory.as_ref().is_none_or(|update| update.dispositions.iter().all(|row| {
                    PlanLineage::existing_inventory_key(&guard.lineage.requirements, &row.id)
                        .is_ok_and(|key| guard.delegation_settled_at.get(&key)
                            .is_none_or(|changed| *changed <= generation))
                }))
            });
        let missing_resolve_revision = !resolve.is_empty()
            && expected_revision.is_none()
            && (resolve_only || !unchanged_since_sampling);
        if missing_revision
            || missing_resolve_revision
            || (expected_revision
                .as_deref()
                .is_some_and(|expected| expected != revision)
                && !delegation_only_since_expected)
        {
            // The revision precondition still forbids applying the write. A
            // matching live receipt only describes the plan already published.
            if guard.durably_published
                && closure.is_some()
                && closure == guard.last_closure
                && let Some(plan) = &guard.plan
            {
                let update = PlanStoreUpdate {
                    current: plan.clone(),
                    effect: PlanUpdateEffect::AlreadySatisfied,
                    lineage: guard.lineage.clone(),
                };
                return Ok(StagedPlanUpdate::new(guard, None, update));
            }
            let reconciliation = Self::conflict_view(
                &guard, &revision, plan.as_deref().or(add.is_some().then_some(&[])), statuses.as_deref(),
                inventory.as_ref(), &resolve, withdrawn.as_ref().map_or(&[], |work| &work.step_ids),
            );
            let reason = if resolve_only && missing_resolve_revision {
                RESOLVE_NEEDS_REVISION
            } else if missing_resolve_revision {
                REQUIREMENT_NEEDS_REVISION
            } else if missing_revision && inventory.is_some() {
                INVENTORY_NEEDS_REVISION
            } else if missing_revision {
                REPLACEMENT_NEEDS_REVISION
            } else {
                "stale plan revision"
            };
            return Err(format!(
                "{reason}; no changes were made. Reconcile against: {reconciliation}"
            ));
        }
        if resolve_only && guard.plan.is_none() {
            return Err("resolve-only requires a stored plan; no changes were made".into());
        }
        let (status_next, related) = if let Some(statuses) = statuses {
            Some(Self::status_plan(
                &guard.plan,
                &guard.lineage,
                statuses,
                explanation.clone(),
                // The fence that admits a replacement also proves the indexes
                // and statuses this sample read are still current; after its own
                // status updates the sample knows every change made since.
                expected_revision.is_some() || unchanged_since_sampling || own_status_updates_only
                    || same_checklist_observation,
                &revision,
            )?)
        } else {
            None
        }.unzip();
        if plan.is_none() && resolve.is_empty() && withdrawn.is_none()
            && status_next
                .as_ref()
                .is_some_and(|next| guard.plan.as_ref() == Some(next))
            && related.as_ref().is_some_and(|related| *related == guard.lineage)
        {
            let update = PlanStoreUpdate {
                current: status_next.ok_or("missing unchanged status update")?,
                effect: PlanUpdateEffect::NoOp,
                lineage: guard.lineage.clone(),
            };
            return Ok(StagedPlanUpdate::new(guard, None, update));
        }
        let mut current = guard.clone();
        let mut lineage = std::mem::take(&mut current.lineage);
        if let Some(related) = related {
            lineage = related;
        }
        if let Some(add) = add {
            plan = Some(with_added_steps(guard.plan.as_ref(), &lineage, add)?);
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
        let plan = if plan.is_none() && withdrawn.is_some() {
            // The rows that stay are known here, so the caller need not repeat them.
            let rows = status_next.as_ref().or(current.plan.as_ref()).ok_or(NOTHING_TO_WITHDRAW)?;
            Some(rows.plan.iter()
                .filter(|row| !withdrawn_ids.contains(&lineage.step_id(&row.step)))
                .map(|row| PlanStepArg::kept(&row.step, row.status))
                .collect::<Vec<_>>())
        } else {
            plan
        };
        let next = if let Some(plan) = plan {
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
                let mapped = if plan.iter().all(|step| step.continues.is_empty()) {
                    HashSet::new()
                } else {
                    mapped_requirement_ids(&lineage.step_requirements)
                };
                account_for_removed_steps(current.plan.as_ref(), &lineage, &mapped, &plan, withdrawn_ids)?;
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
            one_step_in_progress(next.plan.iter().map(|row| (&row.step, row.status)))?;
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
        if !resolve.is_empty() {
            let descendants = lineage.checklist_descendants(&next);
            for id in &resolve {
                if lineage.is_withdrawn(id) {
                    return Err(format!("obligation {id:?} was withdrawn by the user and cannot be marked completed; no changes were made"));
                }
                if lineage.is_delegation_row(id) {
                    return Err(format!("{id:?}: {DELEGATION_ROWS_NOT_RESOLVED} No changes were made."));
                }
                let Some(requirement) = lineage.requirements.get(id).filter(|row| !row.is_input(id)) else {
                    return Err(format!("unknown requirement {id:?}; {REQUIREMENT_ID_HELP}"));
                };
                if requirement.inventory.is_some() {
                    return Err(format!("inventory ID {id:?} requires an explicit disposition; no changes were made"));
                }
                match descendants.get(id.as_str()) {
                    None => {
                        return Err(format!("requirement {id:?} has no mapped checklist steps; {RESTORE_COVERAGE_HELP}"));
                    }
                    Some(steps) if steps.unfinished != 0 => {
                        let open = next.plan.iter()
                            .filter(|step| step.status != StepStatus::Completed)
                            .map(|step| lineage.step_id(&step.step))
                            .filter(|step| lineage.step_requirements.get(step)
                                .is_some_and(|ids| ids.iter().any(|candidate| candidate == id)))
                            .take(8)
                            .collect::<Vec<_>>();
                        return Err(format!("requirement {id:?} still has unfinished descendant steps (first eight) {open:?} after the proposed update; {LEAVE_UNRESOLVED_HELP}"));
                    }
                    _ => {}
                }
            }
            let lineage = Arc::make_mut(&mut lineage);
            for id in resolve {
                lineage.resolved_requirements.insert(id.clone());
                if let Some(requirement) = lineage.requirements.get_mut(&id) {
                    requirement.status = StepStatus::Completed;
                }
            }
        }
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
        // Inventory is a separate action and cannot change checklist statuses.
        // A block changes what a step can do, not which steps there are.
        if lineage_changed && update.effect.is_no_progress() {
            update.effect = if status_only && withdrawn.is_none() {
                PlanUpdateEffect::StatusOnly
            } else {
                PlanUpdateEffect::StructuralRevision
            };
        }
        if !std::sync::Arc::ptr_eq(&current.derived, &guard.derived) {
            // Earlier revisions no longer describe this checklist.
            current.delegation_predecessors.clear();
            current.delegation_settled_at.clear();
            current.host_generation = 0;
            if update.effect != PlanUpdateEffect::ExplanationOnly {
                current.checklist_observation = std::sync::Arc::new(());
            }
            current.last_closure = closure.filter(|_| {
                guard.plan.as_ref().is_some_and(|prior| guard.lineage.has_open_work(prior))
                    && !update.lineage.has_open_work(&update.current)
            });
            current.sampling_owner = sampling_revision
                .filter(|_| {
                    update.effect == PlanUpdateEffect::StatusOnly
                        && (unchanged_since_sampling || own_status_updates_only
                            || same_checklist_observation)
                })
                .map(|sampled| sampled.step);
        }
        // A plan of inventory rows alone has no step that could be the last one.
        let completed = if update.current.plan.is_empty() {
            !update.lineage.has_open_work(&update.current)
        } else {
            update.current.plan.iter().all(|step| step.status == StepStatus::Completed)
        };
        let later_messages = if completed { current.later_messages.take() } else { None };
        let mut staged = StagedPlanUpdate::new(guard, Some(current), update);
        staged.later_messages = later_messages;
        Ok(staged)
    }
}
