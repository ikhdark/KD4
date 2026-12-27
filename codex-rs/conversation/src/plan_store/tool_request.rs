//! Owns the update_plan arguments: their shape plus the checks that need no mutation.

use std::collections::BTreeMap;

use codex_agent_task_store::VerifiedPlanWorkerProof;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::PlanSamplingRevision;
use super::inventory::InventoryUpdate;
use super::scope::PinnedRequirementArg;
use super::scope::PlanInputReference;
use super::scope::PlanScopeInputs;
use crate::plan_store::PlanState;
use crate::plan_store::same_steps;

const INVENTORY_SEPARATE_FROM_RESOLVE: &str =
    "inventory reconciliation is separate from checklist resolve; no changes were made";
const RESOLVE_ONLY_FIELDS: &str =
    "resolve-only cannot edit the explanation or use expected_step_revisions; no changes were made";
const DIFFERENT_STEP_IDS: &str =
    "step_id and id name different steps in one set entry; send one of them; no changes were made";
const ONE_PLAN_FORM: &str =
    "provide exactly one of plan, set, a nonempty pin or inventory, or use resolve with the current expected_revision; no changes were made";

#[derive(Debug, Deserialize)]
#[serde(try_from = "SubmittedStatusUpdate")]
pub struct PlanStatusUpdate {
    pub(super) index: Option<usize>,
    pub(super) step_id: Option<String>,
    pub(super) status: StepStatus,
}

/// One `set` row as sent. `id`, the name that `dispositions` uses, means `step_id`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmittedStatusUpdate {
    index: Option<usize>,
    step_id: Option<String>,
    id: Option<String>,
    status: StepStatus,
}

impl TryFrom<SubmittedStatusUpdate> for PlanStatusUpdate {
    type Error = &'static str;

    fn try_from(row: SubmittedStatusUpdate) -> Result<Self, Self::Error> {
        let SubmittedStatusUpdate { index, step_id, id, status } = row;
        if step_id.is_some() && id.is_some() && step_id != id {
            return Err(DIFFERENT_STEP_IDS);
        }
        Ok(Self { index, step_id: step_id.or(id), status })
    }
}

/// One checklist action, or explicit resolution against the current stored checklist.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanToolArgs {
    pub(super) explanation: Option<String>,
    pub(super) expected_revision: Option<String>,
    #[serde(skip)]
    pub sampling_revision: Option<PlanSamplingRevision>,
    #[serde(skip)]
    pub(super) closure_scope: Option<(String, u64, u64)>,
    pub plan: Option<Vec<PlanStepArg>>,
    pub set: Option<Vec<PlanStatusUpdate>>,
    #[serde(default)]
    pub pin: Vec<PinnedRequirementArg>,
    pub inventory: Option<InventoryUpdate>,
    #[serde(skip)]
    pub validated_receipts: BTreeMap<String, Result<Vec<String>, String>>,
    #[serde(skip)]
    pub verified_worker_proofs: Vec<VerifiedPlanWorkerProof>,
    pub(super) expected_step_revisions: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    pub superseded: Vec<SupersededStep>,
    #[serde(default)]
    pub scope_change_instructions: BTreeMap<String, String>,
    #[serde(default)]
    pub scope_change_refs: BTreeMap<String, PlanInputReference>,
    pub(super) scope_reduction_approval: Option<PlanInputReference>,
    pub(super) scope_change_reviewed_revision: Option<String>,
    #[serde(default)]
    pub(super) resolve: Vec<String>,
    #[serde(skip)]
    pub scope_inputs: Option<PlanScopeInputs>,
    #[serde(skip)]
    pub anchor_work_input: bool,
    #[serde(skip)]
    pub checked_delivery: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupersededStep {
    pub(super) step_id: String,
    pub(super) reason: String,
}

/// A submitted checklist step. `continues` names step IDs from the previous
/// plan whose unfinished obligations this step carries forward.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStepArg {
    pub step: String,
    pub status: StepStatus,
    #[serde(default)]
    pub(super) continues: Vec<String>,
}

impl PlanToolArgs {
    pub fn requested_resolve(&self) -> &[String] {
        &self.resolve
    }

    pub(in crate::plan_store) fn primary_action_count(&self) -> usize {
        usize::from(self.plan.is_some())
            + usize::from(self.set.is_some())
            + usize::from(!self.pin.is_empty())
            + usize::from(self.inventory.is_some())
    }

    pub fn validate_operation(&self) -> Result<(), String> {
        match self.primary_action_count() {
            1 if self.inventory.is_some() && !self.resolve.is_empty() => {
                Err(INVENTORY_SEPARATE_FROM_RESOLVE.into())
            }
            1 => Ok(()),
            0 if !self.resolve.is_empty() => {
                if self.explanation.is_some() || self.expected_step_revisions.is_some() {
                    return Err(RESOLVE_ONLY_FIELDS.into());
                }
                Ok(())
            }
            _ => Err(ONE_PLAN_FORM.into()),
        }
    }

    pub fn bind_closure_scope(&mut self, turn_id: &str, intent_epoch: u64, mutation_revision: u64) {
        self.closure_scope = Some((turn_id.to_owned(), intent_epoch, mutation_revision));
    }

    pub(super) fn requests_scope_change(&self) -> bool {
        !self.superseded.is_empty()
            || !self.scope_change_instructions.is_empty()
            || !self.scope_change_refs.is_empty()
            || self.scope_reduction_approval.is_some()
    }

    /// Only exact, identity-addressed completion is eligible. Explanation is
    /// bound as payload, never used to identify scope or authorize completion.
    pub(in crate::plan_store) fn closure_fingerprint(&self, current: &PlanState) -> Option<[u8; 32]> {
        let expected_revision = self.expected_revision.as_ref()?;
        let scope = self.closure_scope.as_ref()?;
        let plan = current.plan.as_ref()?;
        if self.expected_step_revisions.is_some()
            || self.scope_change_reviewed_revision.is_some()
            || self.requests_scope_change()
        {
            return None;
        }
        match (&self.plan, &self.inventory) {
            (Some(steps), None) if !self.resolve.is_empty()
                && steps.len() == plan.plan.len()
                && steps.iter().zip(&plan.plan).all(|(requested, prior)| {
                    requested.status == StepStatus::Completed
                        && requested.step == prior.step
                        && requested.continues.len() == 1
                        && requested.continues[0] == current.lineage.step_id(&prior.step)
                }) => {}
            (None, None) if self.primary_action_count() == 0 && !self.resolve.is_empty() => {}
            (None, Some(inventory)) if inventory.required.is_empty()
                && !inventory.dispositions.is_empty()
                && inventory.dispositions.iter().all(|row| {
                    row.status.closes()
                }) => {}
            _ => return None,
        }
        let binding = serde_json::to_vec(&(
            expected_revision, scope, &self.plan, &self.resolve, &self.inventory,
            &self.validated_receipts, &self.explanation,
        )).ok()?;
        Some(Sha256::digest(binding).into())
    }

    pub(in crate::plan_store) fn needs_scope_inputs(&self, current: &PlanState) -> bool {
        let previous = current.plan.as_ref();
        ((self.plan.is_some() || self.inventory.is_some()) && previous.is_none())
            || self.anchors_new_work(current)
            || !self.pin.is_empty()
            || !self.superseded.is_empty()
            || (self.requests_scope_change()
                && self.plan.as_ref().is_some_and(|plan| replaces_steps(previous, plan)))
    }

    pub(in crate::plan_store) fn anchors_new_work(&self, current: &PlanState) -> bool {
        self.anchor_work_input
            && (self.inventory.as_ref().is_some_and(|update| !update.required.is_empty())
                || self.plan.as_ref().zip(current.plan.as_ref()).is_some_and(|(plan, old)| {
                    !same_steps(&old.plan, plan.iter().map(|item| &item.step))
                        || old.plan.iter().zip(plan).any(|(old, new)| {
                            // A row already carries its own lineage. A self-continuation
                            // in a retry or explicit resolve isn't a new work anchor.
                            old.status != new.status
                                || (!new.continues.is_empty() && {
                                    let own_id = current.lineage.step_id(&old.step);
                                    new.continues.iter().any(|id| *id != own_id)
                                })
                        })
                        || !self.superseded.is_empty()
                }))
    }
}

/// Whether a submitted plan changes the checklist structurally: its rows differ
/// from the stored ones or carry obligations across.
pub(in crate::plan_store) fn replaces_steps(previous: Option<&UpdatePlanArgs>, plan: &[PlanStepArg]) -> bool {
    previous.is_none_or(|old| !same_steps(&old.plan, plan.iter().map(|item| &item.step)))
        || plan.iter().any(|step| !step.continues.is_empty())
}
