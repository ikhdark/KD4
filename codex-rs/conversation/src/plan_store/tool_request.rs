//! Owns the update_plan arguments: their shape plus the checks that need no mutation.

use codex_protocol::plan_tool::StepBlock;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::PlanSamplingRevision;
use super::inventory::InventoryUpdate;
use super::scope::PlanScopeInputs;
use super::step_graph::AddedStep;
use super::step_graph::StepRef;
use super::withdrawal::WithdrawnWork;
use crate::plan_store::PlanState;
use crate::plan_store::same_steps;

const PROPOSAL_SEPARATE_FROM_WITHDRAWAL: &str =
    "register proposal inventory separately from a withdrawal; no changes were made";
const INVENTORY_SEPARATE_FROM_RESOLVE: &str =
    "inventory reconciliation is separate from checklist resolve; no changes were made";
const RESOLVE_ONLY_FIELDS: &str =
    "resolve-only cannot edit the explanation; no changes were made";
const ADDED_SEPARATE_FROM_WITHDRAWAL: &str =
    "send add and withdrawn in separate calls; no changes were made";
const BLOCK_NEEDS_REASON: &str =
    "status blocked needs a reason that names what is missing (nonblank, up to 2048 bytes); no changes were made";
const DIFFERENT_STEP_IDS: &str =
    "step_id and id name different steps in one set entry; send one of them; no changes were made";
const ONE_PLAN_FORM: &str =
    "provide exactly one of plan, add, set or inventory, or without them withdrawn, or resolve with the current expected_revision; no changes were made";

#[derive(Debug, Deserialize)]
#[serde(try_from = "SubmittedStatusUpdate")]
pub struct PlanStatusUpdate {
    pub(super) index: Option<usize>,
    pub(super) step_id: Option<String>,
    pub(super) status: StepStatus,
    /// Why the step cannot go on. Its row stays pending.
    pub(super) blocked: Option<String>,
}

/// One `set` row as sent. `id`, the name that `dispositions` uses, means `step_id`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmittedStatusUpdate {
    index: Option<usize>,
    step_id: Option<String>,
    id: Option<String>,
    status: SubmittedStatus,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SubmittedStatus {
    Step(StepStatus),
    Blocked(StepBlock),
}

impl TryFrom<SubmittedStatusUpdate> for PlanStatusUpdate {
    type Error = &'static str;

    fn try_from(row: SubmittedStatusUpdate) -> Result<Self, Self::Error> {
        let SubmittedStatusUpdate { index, step_id, id, status, reason } = row;
        if step_id.is_some() && id.is_some() && step_id != id {
            return Err(DIFFERENT_STEP_IDS);
        }
        let (status, blocked) = match (status, reason) {
            (SubmittedStatus::Step(status), _) => (status, None),
            (SubmittedStatus::Blocked(StepBlock::Blocked), Some(reason))
                if !reason.trim().is_empty() && reason.len() <= 2048 => (StepStatus::Pending, Some(reason)),
            (SubmittedStatus::Blocked(StepBlock::Blocked), _) => return Err(BLOCK_NEEDS_REASON),
        };
        Ok(Self { index, step_id: step_id.or(id), status, blocked })
    }
}

/// One checklist action, a withdrawal, or explicit resolution against the current stored checklist.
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
    pub add: Option<Vec<AddedStep>>,
    pub set: Option<Vec<PlanStatusUpdate>>,
    pub inventory: Option<InventoryUpdate>,
    pub withdrawn: Option<WithdrawnWork>,
    #[serde(default)]
    pub(super) resolve: Vec<String>,
    #[serde(skip)]
    pub scope_inputs: Option<PlanScopeInputs>,
    #[serde(skip)]
    pub anchor_work_input: bool,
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
    /// The row that this one is a part of. A kept row that names none keeps its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) under: Option<StepRef>,
    /// The rows that must be completed first. Empty drops them; a kept row without the field keeps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) needs: Option<Vec<StepRef>>,
}

impl PlanStepArg {
    /// A row that says nothing beyond its text and status.
    pub(super) fn kept(step: &str, status: StepStatus) -> Self {
        Self { step: step.to_owned(), status, continues: Vec::new(), under: None, needs: None }
    }
}

impl PlanToolArgs {
    pub fn requested_resolve(&self) -> &[String] {
        &self.resolve
    }

    pub(in crate::plan_store) fn primary_action_count(&self) -> usize {
        usize::from(self.plan.is_some())
            + usize::from(self.add.is_some())
            + usize::from(self.set.is_some())
            + usize::from(self.inventory.is_some())
    }

    pub fn validate_operation(&self) -> Result<(), String> {
        match self.primary_action_count() {
            1 if self.inventory.is_some() && !self.resolve.is_empty() => {
                Err(INVENTORY_SEPARATE_FROM_RESOLVE.into())
            }
            1 if self.withdrawn.is_some() && self.inventory.as_ref().is_some_and(|i| i.proposal.is_some()) => {
                Err(PROPOSAL_SEPARATE_FROM_WITHDRAWAL.into())
            }
            1 if self.withdrawn.is_some() && self.add.is_some() => Err(ADDED_SEPARATE_FROM_WITHDRAWAL.into()),
            1 => Ok(()),
            0 if self.withdrawn.is_some() => Ok(()),
            0 if !self.resolve.is_empty() => {
                if self.explanation.is_some() {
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

    /// The words that this call attributes to the user.
    pub fn quoted_words(&self) -> Option<&str> {
        self.withdrawn.as_ref().map(|work| work.user_words.as_str())
            .or_else(|| Some(self.inventory.as_ref()?.proposal.as_ref()?.user_words.as_str()))
    }

    /// Only exact, identity-addressed completion is eligible. Explanation is
    /// bound as payload, never used to identify scope or authorize completion.
    pub(in crate::plan_store) fn closure_fingerprint(&self, current: &PlanState) -> Option<[u8; 32]> {
        let expected_revision = self.expected_revision.as_ref()?;
        let scope = self.closure_scope.as_ref()?;
        let plan = current.plan.as_ref()?;
        if self.withdrawn.is_some() {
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
            (None, Some(inventory)) if !inventory.adds_requirements()
                && !inventory.dispositions.is_empty()
                && inventory.dispositions.iter().all(|row| {
                    row.status.closes()
                }) => {}
            _ => return None,
        }
        let binding = serde_json::to_vec(&(
            expected_revision, scope, &self.plan, &self.resolve, &self.inventory,
            &self.explanation,
        )).ok()?;
        Some(Sha256::digest(binding).into())
    }

    pub(in crate::plan_store) fn needs_scope_inputs(&self, current: &PlanState) -> bool {
        let previous = current.plan.as_ref();
        ((self.plan.is_some() || self.add.is_some() || self.inventory.is_some()) && previous.is_none())
            || self.anchors_new_work(current)
            || self.withdrawn.is_some()
    }

    pub(in crate::plan_store) fn anchors_new_work(&self, current: &PlanState) -> bool {
        self.anchor_work_input
            && (self.add.is_some()
                || self.inventory.as_ref().is_some_and(InventoryUpdate::adds_requirements)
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
                }))
    }
}

/// Whether a submitted plan changes the checklist structurally: its rows differ
/// from the stored ones or carry obligations across.
pub(in crate::plan_store) fn replaces_steps(previous: Option<&UpdatePlanArgs>, plan: &[PlanStepArg]) -> bool {
    previous.is_none_or(|old| !same_steps(&old.plan, plan.iter().map(|item| &item.step)))
        || plan.iter().any(|step| !step.continues.is_empty())
}
