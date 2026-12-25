mod checked_delivery;
mod input_pins;
mod step_revisions;

use super::APPROVED_PLAN_ID_PREFIX;
use crate::plan_store::removed_steps::account_for_removed_steps;
use crate::plan_store::tool_request::replaces_steps;
use super::mapped_requirement_ids;
use super::PlanLineage;
use super::PlanStore;
use super::PlanStoreUpdate;
use super::PlanToolArgs;
use super::PlanUpdateEffect;
use super::StagedPlanUpdate;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use checked_delivery::certify_checked_delivery;
use input_pins::retain_cited_inputs;
use step_revisions::advance_step_revisions;

const RESOLVE_NEEDS_REVISION: &str = "resolve-only requires the exact current expected_revision";
const REQUIREMENT_NEEDS_REVISION: &str =
    "resolving original requirements requires expected_revision when no unchanged sampling fence is available";
const INVENTORY_NEEDS_REVISION: &str =
    "inventory updates require expected_revision when the plan changed since sampling or no sampling fence is available";
const REPLACEMENT_NEEDS_REVISION: &str =
    "plan replacements require expected_revision when the plan changed since sampling or no sampling fence is available";
const RETIRED_BY_USER: &str =
    "User approved retirement of this exact obligation via request_user_input";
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
        let resolve_only = args.primary_action_count() == 0;
        let guard = self.current.lock().await;
        let checked_delivery = args.checked_delivery && args.expected_revision.as_deref() == Some(guard.revision())
            && args.resolve.is_empty() && args.set.is_some() && args.expected_step_revisions.is_none();
        // The rest of the update is unambiguous without them; the receipt names them as still open.
        if args.resolve.iter().any(|id| !guard.lineage.is_delegation_row(id)) || !resolve_only {
            args.resolve.retain(|id| !guard.lineage.is_delegation_row(id));
        }
        // A revision is an opaque 64-hex identity the caller copies by hand.
        // A 16-character exact prefix still names one revision this owner
        // issued; do not refuse a truncated or mistyped tail as stale.
        // Scope retirement and sealed worker proof require the literal current CAS.
        if args.superseded.is_empty()
            && args.verified_worker_proofs.is_empty()
            && let Some(expected) = args.expected_revision.as_mut()
        {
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
            plan,
            set: statuses,
            pin,
            inventory,
            validated_receipts,
            verified_worker_proofs,
            expected_step_revisions,
            superseded,
            scope_change_instructions,
            scope_change_refs,
            scope_change_reviewed_revision,
            mut resolve,
            scope_inputs,
            anchor_work_input: _,
            checked_delivery: _,
        } = args;
        // A reviewed input revision authorizes nothing by itself: only pin
        // sources and structural retirement read it. Like a structural
        // replacement without retirement, set/resolve ignore a bare one
        // instead of failing a valid update into a full-plan retry.
        let requests_scope_change = !superseded.is_empty()
            || !scope_change_instructions.is_empty()
            || !scope_change_refs.is_empty();
        const STRUCTURAL_REQUIRED: &str =
            "scope changes require a structural plan replacement; no changes were made";
        if plan.is_none() && requests_scope_change {
            return Err(STRUCTURAL_REQUIRED.into());
        }
        let revision = guard.revision().to_string();
        if !superseded.is_empty()
            && (expected_revision.as_deref() != Some(revision.as_str()) || !resolve.is_empty())
        {
            return Err(format!("scope retirement requires the exact current plan revision {revision} and cannot be combined with resolve; no changes were made"));
        }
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
        if !verified_worker_proofs.is_empty() && expected_revision.as_deref() != Some(revision.as_str()) {
            return Err(format!("worker proof requires the exact current plan revision {revision}; no changes were made"));
        }
        let missing_revision =
            (plan.is_some() || inventory.is_some())
                && guard.plan.is_some()
                && expected_revision.is_none()
                && !unchanged_since_sampling;
        // Host edits leave checklist rows intact. A predecessor may still
        // address disjoint inventory, but not overwrite a later settlement.
        // Structural replacements keep the strict fence.
        let delegation_only_since_expected = plan.is_none()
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
                &guard, &revision, plan.as_deref(), statuses.as_deref(),
                inventory.as_ref(), &resolve, &superseded,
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
        let status_next = if let Some(statuses) = statuses {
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
                expected_step_revisions.as_ref(),
                &revision,
            )?)
        } else {
            None
        };
        if !checked_delivery && plan.is_none() && resolve.is_empty()
            && status_next
                .as_ref()
                .is_some_and(|next| guard.plan.as_ref() == Some(next))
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
        // Anchor a checklist to the authentic request, not to its summary.
        // A replacement can start new work after a plan persisted across turns.
        // Retirement still requires the existing scope-authorization path.
        retain_cited_inputs(
            anchor_input,
            pin,
            scope_change_reviewed_revision,
            &scope_inputs,
            &mut lineage,
        )?;
        if let Some(inventory) = inventory {
            Arc::make_mut(&mut lineage).reconcile_inventory(inventory, &validated_receipts, &verified_worker_proofs)?;
        }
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
            PlanToolArgs::validate_full_plan_in_progress(&plan)?;
            let structural = replaces_steps(current.plan.as_ref(), &plan) || !superseded.is_empty();
            let explanation = if structural {
                let mapped = if superseded.is_empty() && plan.iter().all(|step| step.continues.is_empty()) {
                    HashSet::new()
                } else {
                    mapped_requirement_ids(&lineage.step_requirements)
                };
                let explanation = account_for_removed_steps(
                    current.plan.as_ref(), &lineage, &mapped, &plan, &superseded, explanation,
                )?;
                let reduction = Self::authorize_scope_changes(
                    &lineage, &revision, &superseded, &scope_change_instructions,
                    &scope_change_refs, scope_inputs.as_ref(),
                )?;
                let lineage = Arc::make_mut(&mut lineage);
                lineage.revise(current.plan.as_ref(), &plan);
                if let Some((receipt, targets)) = reduction {
                    let mapped = mapped_requirement_ids(&lineage.step_requirements);
                    if targets.keys().any(|id| mapped.contains(id.as_str())) {
                        return Err("the replacement still carries some approved retirement targets; no changes were made".into());
                    }
                    let receipt = serde_json::to_value(receipt).map_err(|error| error.to_string())?;
                    for id in targets.into_keys() {
                        if let Some(requirement) = lineage.requirements.get_mut(&id) {
                            requirement.superseded_reason = Some(RETIRED_BY_USER.into());
                        }
                        lineage.resolved_requirements.remove(&id);
                        lineage.accepted_supersessions.insert(id, receipt.clone());
                    }
                }
                explanation
            } else if requests_scope_change {
                return Err(STRUCTURAL_REQUIRED.into());
            } else {
                explanation
            };
            UpdatePlanArgs {
                explanation,
                plan: plan.into_iter().map(|item| PlanItemArg {
                    step: item.step, status: item.status,
                }).collect(),
            }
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
        // A checked final status can certify the checklist's own input in
        // this CAS. Never infer closure for summaries, extra pins, approved
        // plans, replaced steps, inventory, or a different turn's request.
        certify_checked_delivery(checked_delivery, &mut resolve, scope_inputs, &lineage, &next);
        if !resolve.is_empty() {
            let lineage = Arc::make_mut(&mut lineage);
            let mut descendants_completed = HashMap::<&str, bool>::new();
            for step in &next.plan {
                let step_id = lineage.step_id(&step.step);
                for id in lineage.step_requirements.get(&step_id).into_iter().flatten() {
                    *descendants_completed.entry(id).or_insert(true) &= step.status == StepStatus::Completed;
                }
            }
            for id in resolve {
                if lineage.authorized_supersession(&id).is_some() {
                    return Err(format!("obligation {id:?} was retired by an immutable user decision and cannot be marked completed; no changes were made"));
                }
                if lineage.is_delegation_row(&id) {
                    return Err(format!("{id:?}: {DELEGATION_ROWS_NOT_RESOLVED} No changes were made."));
                }
                if lineage.requirements.get(&id).is_some_and(|r| r.inventory.is_some()) {
                    return Err(format!("inventory ID {id:?} requires an explicit disposition; no changes were made"));
                }
                let pinned = !id.starts_with(APPROVED_PLAN_ID_PREFIX)
                    && lineage.requirements.get(&id).is_some_and(|r| r.source.is_some());
                if !lineage.requirements.contains_key(&id) {
                    return Err(format!("unknown requirement {id:?}; {REQUIREMENT_ID_HELP}"));
                }
                match descendants_completed.get(id.as_str()) {
                    Some(false) => {
                        let open = next.plan.iter()
                            .filter(|step| step.status != StepStatus::Completed)
                            .map(|step| lineage.step_id(&step.step))
                            .filter(|step| lineage.step_requirements.get(step)
                                .is_some_and(|ids| ids.iter().any(|candidate| candidate == &id)))
                            .take(8)
                            .collect::<Vec<_>>();
                        return Err(format!("requirement {id:?} still has unfinished descendant steps (first eight) {open:?} after the proposed update; {LEAVE_UNRESOLVED_HELP}"));
                    }
                    None if !pinned => {
                        return Err(format!("requirement {id:?} is not pinned and has no mapped checklist steps; {RESTORE_COVERAGE_HELP}"));
                    }
                    _ => {}
                }
                lineage.resolved_requirements.insert(id.clone());
                if let Some(requirement) = lineage.requirements.get_mut(&id) {
                    requirement.status = StepStatus::Completed;
                    requirement.superseded_reason = None;
                }
            }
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
        if lineage_changed && update.effect.is_no_progress() {
            update.effect = PlanUpdateEffect::StructuralRevision;
        }
        if !std::sync::Arc::ptr_eq(&current.derived, &guard.derived) {
            // Earlier revisions no longer describe this checklist.
            current.delegation_predecessors.clear();
            current.delegation_settled_at.clear();
            current.host_generation = 0;
            current.host_pins = None;
            if update.effect != PlanUpdateEffect::ExplanationOnly {
                current.checklist_observation = std::sync::Arc::new(());
            }
            current.last_closure = closure.filter(|_| {
                guard.plan.as_ref().is_some_and(|prior| {
                    !guard.lineage.obligation_summary(prior).unresolved.is_empty()
                }) && update.lineage.obligation_summary(&update.current).unresolved.is_empty()
            });
            current.sampling_owner = sampling_revision
                .filter(|_| {
                    update.effect == PlanUpdateEffect::StatusOnly
                        && (unchanged_since_sampling || own_status_updates_only
                            || same_checklist_observation)
                })
                .map(|sampled| sampled.step);
        }
        Ok(StagedPlanUpdate::new(guard, Some(current), update))
    }
}
