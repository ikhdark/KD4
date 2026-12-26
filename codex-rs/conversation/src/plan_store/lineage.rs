//! The obligation ledger: step identity, revision of the step-to-requirement mapping, status aggregation and the pinned or remaining views.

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

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RequirementState {
    Superseded,
    #[serde(untagged)]
    Step(StepStatus),
}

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
    pub(super) fn checklist_kind(&self, id: &str) -> Kind {
        if id.starts_with(APPROVED_PLAN_ID_PREFIX) {
            Kind::ApprovedPlan
        } else if self.source.is_some() {
            Kind::Pin
        } else {
            Kind::Checklist
        }
    }

    pub(super) fn checklist_route(&self, id: &str, mapped: bool) -> (Kind, NextOperation) {
        let kind = self.checklist_kind(id);
        let operation = if kind == Kind::Pin || mapped {
            NextOperation::Resolve
        } else {
            NextOperation::PlanContinues
        };
        (kind, operation)
    }
}

impl PlanLineage {
    pub fn is_input_pin(&self, id: &str) -> bool {
        self.requirements.get(id).is_some_and(|item| item.checklist_kind(id) == Kind::Pin)
    }
    fn requirement_superseded(&self, id: &str, requirement: &PlanRequirement) -> bool {
        requirement.superseded_reason.is_some() && self.authorized_supersession(id).is_some()
    }

    pub(super) fn requirement_completed(requirement: &PlanRequirement) -> bool {
        requirement.status == StepStatus::Completed
            && requirement.superseded_reason.is_none()
            && requirement.inventory.as_ref().is_none_or(|item| {
                item.disposition.as_ref().is_some_and(|disposition| disposition.status.closes())
            })
    }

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
        for (id, requirement) in &self.requirements {
            if self.requirement_superseded(id, requirement) {
                summary.superseded += 1;
            } else if PlanLineage::requirement_completed(requirement) {
                summary.completed += 1;
            } else {
                summary.unresolved.push(id.clone());
            }
        }
        summary
    }

    pub fn step_id(&self, text: &str) -> String {
        // Preserve IDs published by older builds, including renamed steps.
        let legacy = hex::encode(Sha256::digest(text.as_bytes()));
        let key = &legacy[..16];
        if let Some(id) = self.step_identities.get(key).or_else(|| self.step_identities.get(&legacy)) {
            id.clone()
        } else if self.step_requirements.contains_key(&legacy) {
            legacy
        } else {
            key.to_owned()
        }
    }

    /// Current CAS token for a stable step ID; unchanged original steps start at zero.
    pub fn step_revision(&self, step_id: &str) -> u64 {
        self.step_revisions.get(step_id).copied().unwrap_or_default()
    }

    /// Nontrivial scope not already carried by display rows or pinned requirements.
    pub fn remaining_requirements(&self, plan: &UpdatePlanArgs) -> BTreeMap<String, String> {
        self.unrepresented_requirements(plan)
            .map(|row| (row.id.to_owned(), row.text.to_owned()))
            .collect()
    }

    /// Keep routes beside the legacy text map, never in durable scope or completion state.
    pub fn remaining_requirement_view<'a>(&'a self, plan: &UpdatePlanArgs) -> RemainingRequirements<'a> {
        let (text, operations) = self.unrepresented_requirements(plan)
            .map(|row| ((row.id, row.text), (row.id, row.operation)))
            .unzip();
        RemainingRequirements { text, operations }
    }

    /// Open obligations that no checklist row shows. Every consumer projects
    /// pins and inventory separately.
    pub(super) fn unrepresented_requirements<'a>(
        &'a self,
        plan: &UpdatePlanArgs,
    ) -> impl Iterator<Item = RemainingRow<'a>> {
        let coverage = std::cell::OnceCell::new();
        self.requirements.iter().filter_map(move |(id, requirement)| {
            if self.requirement_superseded(id, requirement)
                || Self::requirement_completed(requirement)
                || requirement.inventory.is_some()
                || requirement.checklist_kind(id) == Kind::Pin
            {
                return None;
            }
            let descendants = coverage.get_or_init(|| self.checklist_descendants(plan)).get(id.as_str());
            if descendants.is_some_and(|steps| steps.represented) {
                return None;
            }
            let (_, next_operation) = requirement.checklist_route(id, descendants.is_some());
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

    pub fn pinned_requirements(&self) -> BTreeMap<String, serde_json::Value> {
        self.pin_view(|requirement, source, state| serde_json::json!({
            "text": requirement.text, "source": source, "state": state,
        }))
    }

    pub fn pinned_requirement_states(&self) -> BTreeMap<String, serde_json::Value> {
        self.pin_view(|_, _, state| serde_json::json!({ "state": state }))
    }

    fn pin_view(
        &self,
        project: impl Fn(&PlanRequirement, &PlanInputReference, RequirementState) -> serde_json::Value,
    ) -> BTreeMap<String, serde_json::Value> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            if id.starts_with(APPROVED_PLAN_ID_PREFIX) {
                return None;
            }
            let source = requirement.source.as_ref()?;
            let state = if self.requirement_superseded(id, requirement) {
                RequirementState::Superseded
            } else if requirement.superseded_reason.is_some() {
                RequirementState::Step(StepStatus::Pending)
            } else {
                RequirementState::Step(requirement.status)
            };
            Some((id.clone(), project(requirement, source, state)))
        }).collect()
    }

    pub(super) fn input_id(text: &str, source: &PlanInputReference) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(&(text, source))?;
        Ok(format!("pin-{}", hex::encode(Sha256::digest(bytes))))
    }

    pub(super) fn retain_input(&mut self, text: String, source: PlanInputReference) -> Result<(), serde_json::Error> {
        let id = Self::input_id(&text, &source)?;
        self.retain_identified_input(id, text, source);
        Ok(())
    }

    pub(super) fn retain_identified_input(&mut self, id: String, text: String, source: PlanInputReference) {
        // The approval already has exact, input-bound checklist rows. Adding
        // a pin for the whole message would make the same approval close twice.
        if self.requirements.range(APPROVED_PLAN_ID_PREFIX.to_owned()..)
            .take_while(|(id, _)| id.starts_with(APPROVED_PLAN_ID_PREFIX))
            .any(|(_, requirement)| requirement.source.as_ref() == Some(&source))
        {
            return;
        }
        // Reusing the same input must not reopen finished work.
        self.requirements.entry(id).or_insert(PlanRequirement {
            text, status: StepStatus::Pending, source: Some(source), superseded_reason: None, inventory: None,
        });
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
                && self.authorized_supersession(id).is_none()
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
            ids.retain(|id| self.authorized_supersession(id).is_none());
            ids.sort();
            ids.dedup();
            // Inheritance carries old scope; it must not erase newly introduced
            // acceptance text. A rename may resolve its original IDs explicitly.
            if !ids.iter().any(|id| {
                self.requirements
                    .get(id)
                    .is_some_and(|r| r.text == step.step)
            }) {
                // Reintroducing identical text must not overwrite a retired
                // requirement's original status or supersession record.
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
                        superseded_reason: None,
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
        // Carrying an unresolved legacy proposal forward resumes that work.
        // A structured reduction is immutable; its receipts are not deleted.
        for id in self.step_requirements.values().flatten() {
            if let Some(requirement) = self.requirements.get_mut(id) {
                requirement.superseded_reason = None;
            }
        }
    }

    pub(super) fn update_statuses(&mut self, plan: &UpdatePlanArgs) {
        // Aggregate actual edges once, rather than scanning every step for
        // every historical requirement (including no-longer-active history).
        let mut states = HashMap::<String, (bool, bool, bool, bool)>::new();
        for step in &plan.plan {
            let step_id = self.step_id(&step.step);
            for id in self.step_requirements.get(&step_id).into_iter().flatten() {
                let Some(requirement) = self.requirements.get(id).filter(|r| r.inventory.is_none()) else {
                    continue;
                };
                let state = states
                    .entry(id.clone())
                    .or_insert((true, false, true, false));
                state.0 &= step.status == StepStatus::Completed;
                state.1 |= step.status == StepStatus::InProgress;
                state.2 &= step.step == requirement.text;
                state.3 |= step.status == StepStatus::Completed && step.step != requirement.text;
            }
        }
        for (id, (completed, in_progress, same_text, renamed_completion)) in states {
            if !completed {
                self.resolved_requirements.remove(&id);
            }
            #[expect(
                clippy::expect_used,
                reason = "states contains only existing requirements; the map is unchanged while aggregating"
            )]
            let requirement = self.requirements.get_mut(&id).expect("known requirement");
            requirement.status =
                // A completed obligation stays completed across a completed
                // continuation, even when the checklist text changes. Pending
                // descendants still reopen it and unresolved renames still need resolve.
                if completed && (((same_text || requirement.status == StepStatus::Completed)
                    && (requirement.source.is_none() || id.starts_with(APPROVED_PLAN_ID_PREFIX)))
                    || self.resolved_requirements.contains(&id)) {
                    requirement.superseded_reason = None;
                    StepStatus::Completed
                } else if in_progress || renamed_completion {
                    StepStatus::InProgress
                } else {
                    StepStatus::Pending
                };
        }
    }

    fn restored_steps(plan: &UpdatePlanArgs) -> Vec<PlanStepArg> {
        plan.plan.iter().map(|step| PlanStepArg {
            step: step.step.clone(),
            status: step.status,
            continues: Vec::new(),
        }).collect()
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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) resolved_requirements: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) step_revisions: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) accepted_supersessions: BTreeMap<String, serde_json::Value>,
    /// A missing part of the original ledger is not a completed obligation.
    /// Its only durable encoding is the v2 record's explicit completeness bit.
    #[serde(skip)]
    pub(super) lineage_gap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PlanRequirement {
    pub(super) text: String,
    pub(super) status: StepStatus,
    /// Authentic accepted input that introduced a pinned requirement. Absent
    /// on historical checklist-only obligations; never inferred from summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<PlanInputReference>,
    /// Model-proposed retirement, not accepted user authorization. Kept under
    /// the historical field name for replay compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) superseded_reason: Option<String>,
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
    pub superseded: usize,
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
}

impl RestoredPlanLineage {
    pub fn is_complete(&self) -> bool {
        !self.lineage.lineage_gap
    }

    pub fn with_gap(plan: Option<&UpdatePlanArgs>, prior: Option<Self>) -> Self {
        let mut lineage = prior.map_or_else(
            || Arc::new(PlanLineage::default().reconcile_restored(plan)),
            |prior| prior.lineage,
        );
        Arc::make_mut(&mut lineage).lineage_gap = true;
        Self { lineage, history_head: None }
    }
}

pub(super) fn plan_step_id(step: &str) -> String {
    hex::encode(Sha256::digest(step.as_bytes()))[..16].to_string()
}
