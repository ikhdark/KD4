use super::APPROVED_PLAN_ID_PREFIX;
use super::DELEGATION_ID_PREFIX;
use super::INVENTORY_ID_PREFIX;
use super::mapped_requirement_ids;
use super::PLAN_LINEAGE_GAP_ID;
use super::PLAN_LINEAGE_GAP_TEXT;
use super::plan_step_id;
use super::PlanInputReference;
use super::PlanLineage;
use super::PlanObligationSummary;
use super::PlanRequirement;
use super::PlanStepArg;
use super::SCOPE_REDUCTION_QUESTION_PREFIX;
use super::ScopeReductionReceipt;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RequirementState {
    Superseded,
    #[serde(untagged)]
    Step(StepStatus),
}

impl PlanLineage {
    pub(super) fn authorized_supersession(&self, id: &str) -> Option<&serde_json::Value> {
        let value = self.accepted_supersessions.get(id)?;
        // Legacy free-text input references never proved a structured decision.
        let receipt = ScopeReductionReceipt::deserialize(value).ok()?;
        (receipt.source.input_id.starts_with("msg_user_decision_")
            && receipt.question_id.strip_prefix(SCOPE_REDUCTION_QUESTION_PREFIX)
                .is_some_and(crate::digest_writer::is_sha256_hex))
            .then_some(value)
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

    pub(super) fn reduction_targets(
        &self,
        selectors: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, String> {
        if selectors.is_empty() || selectors.len() > 32 {
            return Err("scope reduction requires 1–32 distinct current step or obligation IDs".into());
        }
        let mapped = mapped_requirement_ids(&self.step_requirements);
        let mut targets = BTreeMap::new();
        for selector in selectors {
            if !self.step_requirements.contains_key(selector) && mapped.contains(selector.as_str()) {
                return Err(format!("scope reduction ID {selector:?} is mapped; cite its current checklist step ID"));
            }
            let mut active = false;
            for id in self.step_requirements.get(selector)
                .map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(selector))
            {
                let Some(requirement) = self.requirements.get(id) else { continue };
                if Self::requirement_completed(requirement) || self.authorized_supersession(id).is_some() {
                    continue;
                }
                if id.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|id| id.starts_with(DELEGATION_ID_PREFIX)) {
                    return Err(format!("host delegation obligation {id:?} must be reconciled by its owner"));
                }
                active = true;
                targets.insert(id.clone(), requirement.text.clone());
            }
            if !active {
                return Err(format!("scope reduction ID {selector:?} has no active original obligations"));
            }
        }
        Ok(targets)
    }

    /// Checklist progress and explanations do not change the review target.
    /// New requirements, changed bindings and authorized retirements do.
    pub fn same_review_scope(&self, prior: &Self) -> bool {
        if std::ptr::eq(self, prior) {
            return true;
        }
        self.lineage_gap == prior.lineage_gap
            && self.accepted_supersessions == prior.accepted_supersessions
            && self.requirements.len() == prior.requirements.len()
            && self.requirements.iter().zip(&prior.requirements).all(|((id, row), (old_id, old))| {
                id == old_id && row.text == old.text && row.source == old.source
                    && match (&row.inventory, &old.inventory) {
                        (Some(a), Some(b)) => a.validation_argv == b.validation_argv
                            && a.worker_evidence == b.worker_evidence
                            && a.spawn == b.spawn && a.native_followup == b.native_followup
                            && a.unlaunched == b.unlaunched,
                        (None, None) => true,
                        _ => false,
                    }
            })
    }

    /// These populations describe requirements, not acceptance of the code.
    pub fn review_counts(&self, inherited: &BTreeSet<String>) -> serde_json::Value {
        let mut prior = 0;
        let mut dispatch = 0;
        let mut checks = 0;
        let mut inspections = 0;
        for (id, row) in &self.requirements {
            if inherited.contains(id) {
                prior += 1;
            } else if id.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|name| name.starts_with(DELEGATION_ID_PREFIX)) {
                dispatch += 1;
            } else if let Some(entry) = &row.inventory {
                if entry.validation_argv.is_some() {
                    checks += 1;
                } else if entry.worker_evidence.is_some() {
                    inspections += 1;
                }
            }
        }
        let bound = checks + inspections;
        serde_json::json!({
            "inherited":prior, "current_dispatch":dispatch, "current_evidence_bound":bound,
            "current_evidence_scope":{"check_only":checks, "source_acquisition":inspections},
            "current_declared":self.requirements.len() - prior - dispatch - bound,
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
        let represented = std::cell::OnceCell::new();
        let mut remaining: BTreeMap<_, _> = self.requirements.iter().filter_map(|(id, requirement)| {
            let closed = self.requirement_superseded(id, requirement)
                || Self::requirement_completed(requirement);
            // Both consumers project pins and inventory separately.
            (!closed && (requirement.source.is_none() || id.starts_with(APPROVED_PLAN_ID_PREFIX))
                && requirement.inventory.is_none()
                && !represented.get_or_init(|| self.represented_requirement_ids(plan)).contains(id.as_str()))
                .then(|| (id.clone(), requirement.text.clone()))
        }).collect();
        if self.lineage_gap {
            remaining.insert(PLAN_LINEAGE_GAP_ID.to_owned(), PLAN_LINEAGE_GAP_TEXT.to_owned());
        }
        remaining
    }

    fn represented_requirement_ids(&self, plan: &UpdatePlanArgs) -> HashSet<&str> {
        let mut represented = HashSet::new();
        for step in &plan.plan {
            let id = self.step_id(&step.step);
            for requirement_id in self.step_requirements.get(&id).into_iter().flatten() {
                if self.requirements.get(requirement_id)
                    .is_some_and(|requirement| requirement.text == step.step)
                {
                    represented.insert(requirement_id.as_str());
                }
            }
        }
        represented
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

    pub(super) fn is_empty(&self) -> bool {
        self.requirements.is_empty()
            && self.step_requirements.is_empty()
            && self.step_identities.is_empty()
            && self.resolved_requirements.is_empty()
            && self.step_revisions.is_empty()
            && self.accepted_supersessions.is_empty()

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
