//! The obligation ledger: step identity, revision of the step-to-requirement mapping, status aggregation, the accepted inputs and the views of open work.

use super::PlanInputReference;
use super::PlanStepArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::plan_tool::pending::Kind;
use codex_protocol::plan_tool::pending::NextOperation;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use serde::Serialize;
use std::sync::Arc;
use super::inventory::InventoryItem;
use super::later_messages::LaterMessages;
use super::later_messages::is_closed;
use super::step_graph::StepDetails;
use super::withdrawal::Withdrawal;
use super::WithdrawalOrder;

#[derive(Default)]
pub(super) struct ChecklistDescendants {
    represented: bool,
    pub(super) unfinished: usize,
}

#[derive(Serialize)]
pub struct RemainingOperation {
    pub(super) next_operation: NextOperation,
    pub(super) unfinished_descendants: usize,
}

pub struct RemainingRequirements<'a> {
    pub text: BTreeMap<&'a str, &'a str>,
    pub operations: BTreeMap<&'a str, RemainingOperation>,
}

pub(super) struct RemainingRow<'a> {
    pub(super) id: &'a str,
    pub(super) text: &'a str,
    pub(super) status: Option<StepStatus>,
    pub(super) operation: RemainingOperation,
}

impl PlanRequirement {
    /// An accepted user input. The steps break it down, so it is never work of its own.
    pub(super) fn is_input(&self, id: &str) -> bool {
        self.source.is_some() && !id.starts_with(APPROVED_PLAN_ID_PREFIX)
    }

    pub(super) fn checklist_route(id: &str, mapped: bool) -> (Kind, NextOperation) {
        let kind = if id.starts_with(APPROVED_PLAN_ID_PREFIX) { Kind::ApprovedPlan } else { Kind::Checklist };
        let operation = if mapped { NextOperation::Resolve } else { NextOperation::PlanContinues };
        (kind, operation)
    }
}

impl PlanLineage {
    pub(super) fn requirement_completed(requirement: &PlanRequirement) -> bool {
        requirement.status == StepStatus::Completed
            && requirement.inventory.as_ref().is_none_or(|item| {
                item.disposition.as_ref().is_some_and(|disposition| disposition.status.closes())
            })
    }

    /// The open work. The user's inputs are open exactly as long as any of it is.
    pub fn obligation_summary(&self, plan: &UpdatePlanArgs) -> PlanObligationSummary {
        if self.requirements.is_empty() && !plan.plan.is_empty() {
            let mut lineage = Self::from_plan(Some(plan));
            lineage.lineage_gap = self.lineage_gap;
            return lineage.obligation_summary(plan);
        }
        let mut summary = PlanObligationSummary::default();
        if self.lineage_gap {
            summary.unresolved.push(PLAN_LINEAGE_GAP_ID.to_owned());
        }
        let mut open_inputs = 0;
        for (id, requirement) in &self.requirements {
            if self.is_withdrawn(id) {
                summary.withdrawn += 1;
            } else if PlanLineage::requirement_completed(requirement) {
                summary.completed += 1;
            } else if requirement.is_input(id) {
                open_inputs += 1;
            } else {
                summary.unresolved.push(id.clone());
            }
        }
        if summary.unresolved.is_empty() {
            summary.completed += open_inputs;
        }
        summary
    }

    pub(super) fn has_open_work(&self, plan: &UpdatePlanArgs) -> bool {
        !self.obligation_summary(plan).unresolved.is_empty()
    }

    /// Keep the inputs of a finished plan closed when the next one starts.
    pub(super) fn close_inputs(&mut self) {
        for (id, requirement) in &mut self.requirements {
            if requirement.is_input(id) {
                requirement.status = StepStatus::Completed;
            }
        }
    }

    pub fn step_id(&self, text: &str) -> String {
        let id = plan_step_id(text);
        self.step_identities.get(&id).cloned().unwrap_or(id)
    }

    /// Whether a step's status or requirements changed after the step was added.
    pub(super) fn step_changed(&self, step_id: &str) -> bool {
        self.step_revisions.contains_key(step_id)
    }

    /// Nontrivial scope not already carried by display rows or accepted inputs.
    pub fn remaining_requirements(&self, plan: &UpdatePlanArgs) -> BTreeMap<String, String> {
        self.unrepresented_requirements(plan)
            .map(|row| (row.id.to_owned(), row.text.to_owned()))
            .collect()
    }

    /// Routes stay beside the text, never in durable scope or completion state.
    pub fn remaining_requirement_view<'a>(&'a self, plan: &UpdatePlanArgs) -> RemainingRequirements<'a> {
        let mut view = RemainingRequirements { text: BTreeMap::new(), operations: BTreeMap::new() };
        for row in self.unrepresented_requirements(plan) {
            view.text.insert(row.id, row.text);
            // What steps carry closes with them, so it asks for nothing.
            if row.operation.next_operation != NextOperation::Resolve {
                view.operations.insert(row.id, row.operation);
            }
        }
        view
    }

    /// Open obligations that no checklist row shows. Every consumer projects
    /// accepted inputs and inventory separately.
    pub(super) fn unrepresented_requirements<'a>(
        &'a self,
        plan: &UpdatePlanArgs,
    ) -> impl Iterator<Item = RemainingRow<'a>> {
        let coverage = std::cell::OnceCell::new();
        self.requirements.iter().filter_map(move |(id, requirement)| {
            if self.is_withdrawn(id)
                || Self::requirement_completed(requirement)
                || requirement.inventory.is_some()
                || requirement.is_input(id)
            {
                return None;
            }
            let descendants = coverage.get_or_init(|| self.checklist_descendants(plan)).get(id.as_str());
            if descendants.is_some_and(|steps| steps.represented) {
                return None;
            }
            let (_, next_operation) = PlanRequirement::checklist_route(id, descendants.is_some());
            Some(RemainingRow {
                id,
                text: &requirement.text,
                status: Some(requirement.status),
                operation: RemainingOperation {
                    next_operation,
                    unfinished_descendants: descendants.map_or(0, |steps| steps.unfinished),
                },
            })
        }).chain(self.lineage_gap.then_some(RemainingRow {
            id: PLAN_LINEAGE_GAP_ID,
            text: PLAN_LINEAGE_GAP_TEXT,
            status: None,
            operation: RemainingOperation {
                next_operation: NextOperation::RecoverHistory,
                unfinished_descendants: 0,
            },
        }))
    }

    /// Only exact text represents a requirement, but every mapped step gates resolution.
    pub(super) fn checklist_descendants(&self, plan: &UpdatePlanArgs) -> HashMap<&str, ChecklistDescendants> {
        let mut coverage = HashMap::<&str, ChecklistDescendants>::new();
        for step in &plan.plan {
            let id = self.step_id(&step.step);
            for requirement_id in self.step_requirements.get(&id).into_iter().flatten() {
                let steps = coverage.entry(requirement_id).or_default();
                steps.unfinished += usize::from(step.status != StepStatus::Completed);
                steps.represented |= self.requirements.get(requirement_id)
                    .is_some_and(|requirement| requirement.text == step.step);
            }
        }
        coverage
    }

    /// The accepted user inputs with their exact text, for the record that survives compaction.
    pub fn pinned_requirements(&self, plan: &UpdatePlanArgs) -> BTreeMap<String, serde_json::Value> {
        let open_work = self.has_open_work(plan);
        self.requirements.iter().filter(|(id, requirement)| requirement.is_input(id)).map(|(id, requirement)| {
            let state = if open_work && !Self::requirement_completed(requirement) {
                StepStatus::Pending
            } else {
                StepStatus::Completed
            };
            (id.clone(), serde_json::json!({
                "text": requirement.text, "source": requirement.source, "state": state,
            }))
        }).collect()
    }

    pub(super) fn input_id(text: &str, source: &PlanInputReference) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(&(text, source))?;
        Ok(format!("pin-{}", hex::encode(Sha256::digest(bytes))))
    }

    pub(super) fn retain_input(&mut self, text: String, source: PlanInputReference) -> Result<(), serde_json::Error> {
        let id = Self::input_id(&text, &source)?;
        // The approval already has exact, input-bound checklist rows. Adding
        // the whole message would repeat the same approval.
        if self.requirements.range(APPROVED_PLAN_ID_PREFIX.to_owned()..)
            .take_while(|(id, _)| id.starts_with(APPROVED_PLAN_ID_PREFIX))
            .any(|(_, requirement)| requirement.source.as_ref() == Some(&source))
        {
            return Ok(());
        }
        // More steps for the same input reopen it, and close it with them.
        self.requirements.entry(id).or_insert(PlanRequirement {
            text, status: StepStatus::Pending, source: Some(source), inventory: None,
        }).status = StepStatus::Pending;
        Ok(())
    }

    /// Model-facing checklist identity; durable snapshots retain scope history.
    pub fn checklist_metadata(&self) -> Self {
        Self {
            step_identities: self.step_identities.clone(),
            step_revisions: self.step_revisions.clone(),
            ..Self::default()
        }
    }

    pub(super) fn orphan(&self, id: &str, mapped: &HashSet<&str>) -> Option<&PlanRequirement> {
        self.requirements.get(id).filter(|requirement| {
            !Self::requirement_completed(requirement)
                && !self.is_withdrawn(id)
                && !mapped.contains(id)
        })
    }

    pub(super) fn revise(
        &mut self,
        previous_plan: Option<&UpdatePlanArgs>,
        steps: &[PlanStepArg],
    ) {
        let previous_ids = previous_plan
            .into_iter()
            .flat_map(|plan| &plan.plan)
            .map(|step| (step.step.as_str(), self.step_id(&step.step)))
            .collect::<HashMap<_, _>>();
        let mut references = HashMap::<String, usize>::new();
        for step in steps {
            let mut sources = step.continues.iter().cloned().collect::<HashSet<_>>();
            sources.extend(previous_ids.get(step.step.as_str()).cloned());
            for id in sources {
                *references.entry(id).or_default() += 1;
            }
        }
        let previous = std::mem::take(&mut self.step_requirements);
        self.step_identities.clear();
        for step in steps {
            let text_id = plan_step_id(&step.step);
            // A one-to-one continuation is a rename, not a new step. New split
            // and merge steps retain the original obligations under new IDs.
            let continued_id = (step.continues.len() == 1)
                .then(|| &step.continues[0])
                .filter(|id| references.get(*id) == Some(&1));
            let mut step_id = previous_ids
                .get(step.step.as_str())
                .cloned()
                .or_else(|| continued_id.cloned())
                .unwrap_or_else(|| text_id.clone());
            if !previous_ids.contains_key(step.step.as_str())
                && !continued_id.is_some_and(|id| previous.contains_key(id))
                && previous_plan.is_some()
            {
                step_id = uuid::Uuid::now_v7().to_string();
            }
            if step_id != text_id {
                self.step_identities
                    .insert(text_id.clone(), step_id.clone());
            }
            let mut ids = previous.get(&step_id).cloned().unwrap_or_default();
            for source in &step.continues {
                ids.extend(previous.get(source).into_iter().flatten().cloned());
                if !previous.contains_key(source) && self.requirements.contains_key(source) {
                    ids.push(source.clone());
                }
            }
            ids.retain(|id| !self.is_withdrawn(id));
            ids.sort();
            ids.dedup();
            // Inheritance carries old scope; it must not erase newly introduced
            // acceptance text. A rename may resolve its original IDs explicitly.
            if !ids.iter().any(|id| {
                self.requirements
                    .get(id)
                    .is_some_and(|r| r.text == step.step)
            }) {
                // The same text can return after it was withdrawn or completed.
                // That is new work: what was recorded before keeps its ID.
                let id = if self.requirements.contains_key(&text_id) {
                    uuid::Uuid::now_v7().to_string()
                } else {
                    text_id
                };
                self.requirements.insert(
                    id.clone(),
                    PlanRequirement {
                        text: step.step.clone(),
                        status: step.status,
                        source: None,
                        inventory: None,
                    },
                );
                ids.push(id);
            }
            ids.sort();
            ids.dedup();
            self.step_requirements.insert(step_id, ids);
        }
        self.step_revisions
            .retain(|step_id, _| self.step_requirements.contains_key(step_id));
    }

    pub(super) fn update_statuses(&mut self, plan: &UpdatePlanArgs) {
        // Aggregate actual edges once, rather than scanning every step for
        // every historical requirement (including no-longer-active history).
        let mut states = HashMap::<String, (bool, bool)>::new();
        for step in &plan.plan {
            let step_id = self.step_id(&step.step);
            for id in self.step_requirements.get(&step_id).into_iter().flatten() {
                if self.requirements.get(id).is_none_or(|r| r.inventory.is_some() || r.is_input(id)) {
                    continue;
                }
                let state = states
                    .entry(id.clone())
                    .or_insert((true, false));
                state.0 &= step.status == StepStatus::Completed;
                state.1 |= step.status != StepStatus::Pending;
            }
        }
        for (id, (completed, begun)) in states {
            #[expect(
                clippy::expect_used,
                reason = "states contains only existing requirements; the map is unchanged while aggregating"
            )]
            let requirement = self.requirements.get_mut(&id).expect("known requirement");
            requirement.status =
                // The caller said which steps carry it on. When all of those are done, so is it,
                // whatever text they have now. An unfinished one reopens it.
                if completed {
                    StepStatus::Completed
                } else if begun {
                    StepStatus::InProgress
                } else {
                    StepStatus::Pending
                };
        }
    }

    fn restored_steps(plan: &UpdatePlanArgs) -> Vec<PlanStepArg> {
        plan.plan.iter().map(|step| PlanStepArg::kept(&step.step, step.status)).collect()
    }

    pub(super) fn from_plan(plan: Option<&UpdatePlanArgs>) -> Self {
        let mut lineage = Self::default();
        if let Some(plan) = plan {
            lineage.revise(None, &Self::restored_steps(plan));
        }
        lineage
    }

    /// Reconcile restored lineage with the owning checklist, retaining
    /// original obligations even when they are no longer mapped to a step.
    /// A partial lineage must not make a pending checklist appear resolved.
    pub(super) fn reconcile_restored(mut self, plan: Option<&UpdatePlanArgs>) -> Self {
        let Some(plan) = plan else {
            return self;
        };
        for ids in self.step_requirements.values_mut() {
            ids.retain(|id| self.requirements.contains_key(id));
        }
        self.revise(Some(plan), &Self::restored_steps(plan));
        self.update_statuses(plan);
        self
    }
}

/// Original obligations survive checklist replacements and renamed steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanLineage {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) requirements: BTreeMap<String, PlanRequirement>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) step_requirements: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) step_identities: BTreeMap<String, String>,
    /// Closed by hand in earlier versions. Kept so that old plans still read and hash the same.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) resolved_requirements: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) step_revisions: BTreeMap<String, u64>,
    /// Sub-steps, prerequisites and blocks, by step ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) step_details: BTreeMap<String, StepDetails>,
    /// What the user took back, by obligation ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) withdrawn: BTreeMap<String, Withdrawal>,
    /// A missing part of the original ledger is not a completed obligation.
    /// Its only durable encoding is the record's explicit completeness bit.
    #[serde(skip)]
    pub(super) lineage_gap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PlanRequirement {
    pub(super) text: String,
    pub(super) status: StepStatus,
    /// The accepted input that this requirement keeps, or that approved it. Absent
    /// on checklist-only obligations; never inferred from summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<PlanInputReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) inventory: Option<InventoryItem>,
}

pub(super) const PLAN_LINEAGE_GAP_ID: &str = "plan-lineage-unverified";

pub(super) const PLAN_LINEAGE_GAP_TEXT: &str =
    "Original plan lineage is incomplete; recover the missing durable history before relying on checklist completion.";

pub(super) const APPROVED_PLAN_ID_PREFIX: &str = "approved-plan:";

/// Derived checklist state, never a validation or publication receipt. Keeping
/// the unresolved IDs separate avoids reconstructing obligations from prose.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanObligationSummary {
    pub completed: usize,
    pub withdrawn: usize,
    pub unresolved: Vec<String>,
}

pub(super) fn mapped_requirement_ids(step_requirements: &BTreeMap<String, Vec<String>>) -> HashSet<&str> {
    step_requirements.values().flatten().map(String::as_str).collect()
}

/// Canonical lineage already prepared for the matching restored checklist.
#[derive(Debug)]
pub struct RestoredPlanLineage {
    pub(super) lineage: Arc<PlanLineage>,
    pub(super) history_head: Option<String>,
    pub(super) withdrawal_order: Arc<WithdrawalOrder>,
    pub(super) later_messages: LaterMessages,
}

impl RestoredPlanLineage {
    pub fn is_complete(&self) -> bool {
        !self.lineage.lineage_gap
    }

    pub fn with_gap(plan: Option<&UpdatePlanArgs>) -> Self {
        let mut lineage = PlanLineage::default().reconcile_restored(plan);
        lineage.lineage_gap = true;
        let later_messages = LaterMessages {
            earlier_unknown: plan.is_some_and(|plan| !is_closed(plan, Some(&lineage))),
            ..Default::default()
        };
        Self { lineage: Arc::new(lineage), history_head: None, withdrawal_order: Default::default(), later_messages }
    }
}

pub(super) fn plan_step_id(step: &str) -> String {
    hex::encode(Sha256::digest(step.as_bytes()))[..16].to_string()
}
