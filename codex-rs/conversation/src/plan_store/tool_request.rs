//! Owns the update_plan arguments: their shape plus the checks that need no mutation.

use codex_protocol::plan_tool::StepBlock;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;
use serde::de::IgnoredAny;

use super::PlanSamplingRevision;
use super::inventory::InventoryUpdate;
use super::scope::PlanScopeInputs;
use super::step_graph::AddedStep;
use super::step_graph::StepRef;
use super::withdrawal::WithdrawnWork;
use crate::plan_store::INVENTORY_ID_PREFIX;
use crate::plan_store::PlanLineage;
use crate::plan_store::PlanState;
use crate::plan_store::same_steps;

const PLAN_STATES_EVERY_ROW: &str =
    "plan states every row with its status, so add and set have no place beside it; no changes were made";
const BLOCK_NEEDS_REASON: &str =
    "status blocked needs a reason that names what is missing (nonblank, up to 2048 bytes); no changes were made";
const DIFFERENT_STEP_IDS: &str =
    "step_id and id name different steps in one set entry; send one of them; no changes were made";
const NOTHING_TO_CHANGE: &str =
    "provide plan, add, set, inventory, withdrawn or explanation; no changes were made";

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

/// What to change in the stored checklist. Everything given is applied in one update.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanToolArgs {
    pub(super) explanation: Option<String>,
    /// Shows that indexes were read in the current checklist. Steps named by ID need no proof.
    pub(super) expected_revision: Option<String>,
    #[serde(skip)]
    pub sampling_revision: Option<PlanSamplingRevision>,
    pub plan: Option<Vec<PlanStepArg>>,
    pub add: Option<Vec<AddedStep>>,
    pub set: Option<Vec<PlanStatusUpdate>>,
    pub inventory: Option<InventoryUpdate>,
    pub withdrawn: Option<WithdrawnWork>,
    /// Earlier versions closed the first text of a renamed step by hand. It closes with its steps.
    #[serde(rename = "resolve")]
    _resolve: Option<IgnoredAny>,
    #[serde(skip)]
    pub scope_inputs: Option<PlanScopeInputs>,
    #[serde(skip)]
    pub anchor_work_input: bool,
    /// The withdrawal named only workers, which have been ended.
    #[serde(skip)]
    only_ended_workers: bool,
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
    pub fn validate_operation(&self) -> Result<(), String> {
        if self.plan.is_some() && (self.add.is_some() || self.set.is_some()) {
            return Err(PLAN_STATES_EVERY_ROW.into());
        }
        let changes = self.plan.is_some() || self.add.is_some() || self.set.is_some()
            || self.inventory.is_some() || self.withdrawn.is_some()
            || self.explanation.is_some() || self._resolve.is_some() || self.only_ended_workers;
        if changes { Ok(()) } else { Err(NOTHING_TO_CHANGE.into()) }
    }

    /// Completes one step for the host, which has its result.
    pub fn completing(step_id: &str) -> Self {
        Self {
            set: Some(vec![PlanStatusUpdate {
                index: None, step_id: Some(step_id.to_owned()), status: StepStatus::Completed, blocked: None,
            }]),
            ..Self::default()
        }
    }

    /// Adds rows to a new checklist for work that the caller's own rows do not cover.
    pub fn append_steps(&mut self, steps: Vec<String>) {
        if let Some(plan) = &mut self.plan {
            plan.extend(steps.iter().map(|step| PlanStepArg::kept(step, StepStatus::Pending)));
        }
    }

    /// Takes the workers' rows out of a withdrawal and names their assignments. Ending a worker
    /// closes its row, so the caller does that first.
    pub fn take_withdrawn_workers(
        &mut self,
        lineage: &PlanLineage,
        sender_thread_id: &str,
    ) -> Vec<codex_agent_task_store::AssignmentId> {
        let Some(work) = &mut self.withdrawn else { return Vec::new() };
        let workers = lineage.open_spawn_bindings(sender_thread_id)
            .filter(|(id, _)| work.step_ids.iter()
                .any(|named| named.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(named) == *id))
            .map(|(id, binding)| (id.to_owned(), binding.assignment_id))
            .collect::<Vec<_>>();
        work.step_ids.retain(|named| {
            let named = named.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(named);
            !workers.iter().any(|(id, _)| id == named)
        });
        if !workers.is_empty() && work.step_ids.is_empty() {
            self.withdrawn = None;
            self.only_ended_workers = true;
        }
        workers.into_iter().map(|(_, assignment)| assignment).collect()
    }

    /// The words that this call attributes to the user, if it quotes any.
    pub fn quoted_words(&self) -> Option<&str> {
        self.withdrawn.as_ref()?.user_words.as_deref()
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
