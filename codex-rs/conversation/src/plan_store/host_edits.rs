//! Owns plan edits that the host stages without an update_plan call.

use std::sync::Arc;

use codex_protocol::plan_tool::UpdatePlanArgs;
use crate::plan_store::PlanLineage;
use crate::plan_store::PlanState;
use crate::plan_store::PlanStoreUpdate;
use crate::plan_store::PlanUpdateEffect;
use crate::plan_store::StagedPlanUpdate;
use crate::plan_store::PlanScopeInputs;
use crate::plan_store::PlanStore;

/// Retain the caller's pre-delegation revision and a bounded tail of recent revisions.
pub(super) const MAX_DELEGATION_PREDECESSORS: usize = 16;

pub(in crate::plan_store) enum HostEdit {
    Delegation { settled: Option<String> },
    Steering,
}

impl<'a> StagedPlanUpdate<'a> {
    pub(in crate::plan_store) fn host(
        current: tokio::sync::MutexGuard<'a, PlanState>,
        mut next: PlanState,
        edit: HostEdit,
    ) -> Option<Self> {
        let changed = next.lineage != current.lineage;
        let reset_sampling = match edit {
            HostEdit::Delegation { settled } => {
                if let Some(key) = settled {
                    next.delegation_settled_at.insert(key, current.host_generation + 1);
                }
                // A retry may still need a durable checkpoint. Only creating
                // the first implicit plan changes the checklist observation.
                if !changed && current.durably_published {
                    return None;
                }
                current.plan.is_none()
            }
            HostEdit::Steering => {
                if !changed {
                    return None;
                }
                true // New user scope invalidates the sampling fence.
            }
        };
        if reset_sampling {
            next.sampling_owner = None;
            next.checklist_observation = Arc::new(());
        }
        // Both edits leave existing checklist rows intact. Keep the caller's
        // pre-edit revision usable for non-structural updates.
        if changed && current.plan.is_some() {
            let previous = current.revision().to_string();
            next.host_generation += 1;
            if !next.delegation_predecessors.contains(&previous) {
                if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                    // Keep the revision visible before this run of host edits.
                    next.delegation_predecessors.remove(1);
                }
                next.delegation_predecessors.push(previous);
            }
        }
        let plan = next.plan.get_or_insert_with(|| UpdatePlanArgs {
            explanation: None,
            plan: Vec::new(),
        }).clone();
        next.derived = Default::default();
        next.last_closure = None;
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Some(Self::new(current, Some(next), update))
    }
}

impl PlanStore {
    /// Stage authentic steering with the existing obligation owner. The caller
    /// appends the input and resulting plan snapshot in the same history batch.
    pub async fn stage_steering(
        &self,
        inputs: PlanScopeInputs,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        let current = self.current.lock().await;
        // Steering is conversation input, not a request to create a checklist
        // or restart a finished one, and a worker that still runs is neither.
        // A later plan still anchors all accepted inputs for this turn via
        // PlanScopeInputs::for_turn.
        let Some(plan) = current.plan.as_ref() else {
            return Ok(None);
        };
        if current.lineage.obligation_summary(plan).unresolved.iter()
            .all(|id| current.lineage.is_delegation_row(id))
        {
            return Ok(None);
        }
        let mut next = current.clone();
        for input in inputs.turn_inputs {
            let id = PlanLineage::input_id(&input.text, &input.source)?;
            if !next.lineage.requirements.contains_key(&id) {
                next.later_messages.add(&input.text);
            }
            Arc::make_mut(&mut next.lineage).retain_input(input.text, input.source)?;
        }
        Ok(StagedPlanUpdate::host(current, next, HostEdit::Steering))
    }
}
