use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use tokio::sync::Mutex;

#[path = "plan_store_legacy.rs"]
mod legacy;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanUpdateEffect {
    Initial,
    StructuralRevision,
    StatusOnly,
    NoOp,
    AlreadySatisfied,
}

impl PlanUpdateEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::StructuralRevision => "structural_revision",
            Self::StatusOnly => "status_only",
            Self::NoOp => "no_op",
            Self::AlreadySatisfied => "already_satisfied",
        }
    }

    pub fn is_no_progress(self) -> bool {
        matches!(self, Self::NoOp | Self::AlreadySatisfied)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStoreUpdate {
    pub current: UpdatePlanArgs,
    pub effect: PlanUpdateEffect,
    pub lineage: PlanLineage,
}

/// Original obligations survive checklist replacements and renamed steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanLineage {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    requirements: BTreeMap<String, PlanRequirement>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_requirements: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_identities: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    workflow: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    resolved_requirements: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_revisions: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    accepted_supersessions: BTreeMap<String, serde_json::Value>,
    /// Read-only historical fields, used only to authenticate pre-retirement
    /// revisions. Reconciliation drops them; no retired behavior is executed.
    #[serde(flatten)]
    legacy_metadata: BTreeMap<String, serde_json::Value>,
}






#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PlanRequirement {
    text: String,
    status: StepStatus,
    /// Authentic accepted input that introduced a pinned requirement. Absent
    /// on historical checklist-only obligations; never inferred from summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<PlanInputReference>,
    /// Model-proposed retirement, not accepted user authorization. Kept under
    /// the historical field name for replay compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory: Option<InventoryItem>,
}

const INVENTORY_ID_PREFIX: &str = "inventory:";
const DELEGATION_ID_PREFIX: &str = "host-delegation-";

use codex_agent_task_store::{AssignmentId, PlanWorkerProofTarget, VerifiedPlanWorkerProof};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerEvidenceRequirement {
    assignment_id: AssignmentId,
    criterion_id: String,
    requirement: String,
}

impl WorkerEvidenceRequirement {
    fn matches(&self, proof: &VerifiedPlanWorkerProof) -> bool {
        self.assignment_id == proof.target.assignment_id
            && self.criterion_id == proof.target.criterion_id
            && self.requirement == proof.requirement
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct InventoryItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disposition: Option<InventoryDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    validation_argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_evidence: Option<WorkerEvidenceRequirement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InventoryStatus {
    Verified,
    NoDefect,
    NotApplicable,
    Blocked,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryDisposition {
    status: InventoryStatus,
    evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    validation_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_proof: Option<VerifiedPlanWorkerProof>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryUpdate {
    #[serde(default)]
    required: Vec<InventoryEntry>,
    #[serde(default)]
    dispositions: Vec<InventoryDispositionUpdate>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InventoryEntry {
    id: String,
    requirement: String,
    validation_argv: Option<Vec<String>>,
    worker_evidence: Option<WorkerEvidenceRequirement>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InventoryDispositionUpdate {
    id: String,
    status: InventoryStatus,
    evidence: String,
    validation_receipt_id: Option<String>,
    worker_proof: Option<PlanWorkerProofTarget>,
}

impl InventoryUpdate {
    pub fn has_worker_evidence(&self) -> bool {
        self.required.iter().any(|row| row.worker_evidence.is_some())
            || self.worker_proofs().next().is_some()
    }

    pub fn worker_proofs(&self) -> impl Iterator<Item = &PlanWorkerProofTarget> {
        self.dispositions.iter().filter_map(|row| row.worker_proof.as_ref())
    }

    pub fn validation_receipts(&self) -> impl Iterator<Item = &str> {
        self.dispositions.iter().filter_map(|update| update.validation_receipt_id.as_deref())
    }
}

/// Derived checklist state, never a validation or publication receipt. Keeping
/// the unresolved IDs separate avoids reconstructing obligations from prose.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanObligationSummary {
    pub completed: usize,
    pub superseded: usize,
    pub unresolved: Vec<String>,
}

impl PlanLineage {
    /// Summary prose is not a transition. Only the checklist owner can retire
    /// an identified or unambiguous legacy anchor, including authorized supersession.
    pub fn compaction_anchor_closed(&self, anchor: &str, superseded: bool) -> bool {
        let anchor = anchor.trim().trim_start_matches("- ");
        let (id, requirement) = if anchor.starts_with('[') {
            let Some((id, text)) = anchor.strip_prefix('[').and_then(|rest| rest.split_once(']')) else {
                return false;
            };
            let Some(requirement) = self.requirements.get(id) else {
                return false;
            };
            if text.trim() != requirement.text {
                return false;
            }
            (id, requirement)
        } else {
            // Older checkpoints did not carry IDs. Bind only a unique exact
            // text match to this same owner; never guess between requirements
            // or accept summary prose as a completion/scope-change transition.
            let mut matches = self.requirements.iter()
                .filter(|(_, requirement)| requirement.text == anchor);
            let Some((id, requirement)) = matches.next() else {
                return false;
            };
            if matches.next().is_some() {
                return false;
            }
            (id.as_str(), requirement)
        };
        if superseded {
                requirement.superseded_reason.is_some()
                    && self.accepted_supersessions.contains_key(id)
            } else {
                requirement.status == StepStatus::Completed
                    && requirement.superseded_reason.is_none()
            }
    }

    pub fn obligation_summary(&self, plan: &UpdatePlanArgs) -> PlanObligationSummary {
        if self.requirements.is_empty() && !plan.plan.is_empty() {
            return Self::from_plan(Some(plan)).obligation_summary(plan);
        }
        let mut summary = PlanObligationSummary::default();
        for (id, requirement) in &self.requirements {
            if requirement.superseded_reason.is_some()
                && self.accepted_supersessions.contains_key(id)
            {
                summary.superseded += 1;
            } else if requirement.status == StepStatus::Completed
                && requirement.superseded_reason.is_none()
            {
                summary.completed += 1;
            } else {
                summary.unresolved.push(id.clone());
            }
        }
        summary
    }

    pub fn step_id(&self, text: &str) -> String {
        let key = plan_step_id(text);
        // Preserve IDs published by older builds, including renamed steps.
        let legacy = hex::encode(Sha256::digest(text.as_bytes()));
        self.step_identities
            .get(&key)
            .or_else(|| self.step_identities.get(&legacy))
            .cloned()
            .or_else(|| {
                self.step_requirements
                    .contains_key(&legacy)
                    .then_some(legacy)
            })
            .unwrap_or(key)
    }

    /// Nontrivial scope not already carried by display rows or pinned requirements.
    pub fn remaining_requirements(&self, plan: &UpdatePlanArgs) -> BTreeMap<String, String> {
        self.obligation_summary(plan).unresolved.into_iter().filter_map(|id| {
            let requirement = self.requirements.get(&id)?;
            // Both consumers project pins and inventory separately.
            if requirement.source.is_some() || requirement.inventory.is_some() {
                return None;
            }
            (!plan.plan.iter().any(|step| {
                step.step == requirement.text
                    && self.step_requirements.get(&self.step_id(&step.step))
                        .is_some_and(|ids| ids.contains(&id))
            })).then(|| (id, requirement.text.clone()))
        }).collect()
    }

    pub fn pinned_requirements(&self) -> BTreeMap<String, serde_json::Value> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            let source = requirement.source.as_ref()?;
            let state = if requirement.superseded_reason.is_some()
                && self.accepted_supersessions.contains_key(id)
            {
                "superseded"
            } else {
                match requirement.status {
                    StepStatus::Pending => "pending",
                    StepStatus::InProgress => "in_progress",
                    StepStatus::Completed => "completed",
                }
            };
            Some((id.clone(), serde_json::json!({
                "text": requirement.text, "source": source, "state": state,
            })))
        }).collect()
    }

    fn completed_validation_receipts(
        &self,
    ) -> impl Iterator<Item = (&str, &PlanRequirement, &[String], &str)> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            let item = requirement.inventory.as_ref()?;
            let disposition = item.disposition.as_ref()?;
            if requirement.status != StepStatus::Completed
                || requirement.superseded_reason.is_some()
                || disposition.status != InventoryStatus::Verified
            {
                return None;
            }
            Some((
                id.as_str(),
                requirement,
                item.validation_argv.as_deref()?,
                disposition.validation_receipt_id.as_deref()?,
            ))
        })
    }

    /// Inventory rows are independent of the checklist and returned by exact external ID.
    pub fn inventory(&self) -> BTreeMap<&str, serde_json::Value> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            let item = requirement.inventory.as_ref()?;
            let external_id = id.strip_prefix(INVENTORY_ID_PREFIX)?;
            let mut row = serde_json::json!({"requirement": requirement.text});
            if let Some(identity) = &item.validation_argv {
                row["validation_argv"] = serde_json::json!(identity);
            }
            if let Some(requirement) = &item.worker_evidence {
                row["worker_evidence"] = serde_json::json!(requirement);
            }
            if let Some(reference) = self.accepted_supersessions.get(id) {
                row["disposition"] = serde_json::json!({
                    "status": "superseded", "evidence": requirement.superseded_reason, "source": reference,
                });
            } else if let Some(disposition) = &item.disposition {
                row["disposition"] = serde_json::json!(disposition);
            }
            Some((external_id, row))
        }).collect()
    }

    fn reconcile_inventory(
        &mut self, update: InventoryUpdate,
        validated_receipts: &BTreeMap<String, Result<Vec<String>, String>>,
        verified_worker_proof: Option<VerifiedPlanWorkerProof>,
    ) -> Result<(), String> {
        fn obligation_id(id: &str) -> Result<String, String> {
            if id.is_empty() || id.len() > 128
                || id.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
            {
                return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
            }
            Ok(format!("{INVENTORY_ID_PREFIX}{id}"))
        }
        fn valid_text(value: &str) -> bool {
            !value.trim().is_empty() && value.len() <= 2048
        }
        if update.required.is_empty() && update.dispositions.is_empty() {
            return Err("inventory requires at least one required entry or disposition; no changes were made".into());
        }
        let mut seen = HashSet::new();
        for InventoryEntry { id, requirement, validation_argv, worker_evidence } in update.required {
            if id.starts_with(DELEGATION_ID_PREFIX) {
                return Err("host delegation inventory IDs are registered by the harness; no changes were made".into());
            }
            let key = obligation_id(&id)?;
            if !valid_text(&requirement) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid requirement for {id:?}; no changes were made"));
            }
            if validation_argv.as_ref().is_some_and(|identity| identity.first().is_none_or(|arg| arg.trim().is_empty())) {
                return Err(format!("inventory ID {id:?} has an invalid validation command; no changes were made"));
            }
            if let Some(worker) = &worker_evidence
                && (validation_argv.is_some() || !valid_text(&worker.criterion_id)
                    || !valid_text(&worker.requirement)
                    || worker.requirement.strip_prefix("inspect:").is_none_or(str::is_empty))
            {
                return Err(format!("inventory ID {id:?} requires a single inspect:path worker policy; no changes were made"));
            }
            if let Some(prior) = self.requirements.get(&key) {
                if prior.inventory.as_ref().is_none_or(|item|
                    item.validation_argv != validation_argv || item.worker_evidence != worker_evidence)
                    || prior.text != requirement {
                    return Err(format!("inventory ID {id:?} already has a different requirement; no changes were made"));
                }
                continue;
            }
            self.requirements.insert(key, PlanRequirement {
                text: requirement,
                status: StepStatus::Pending,
                source: None,
                superseded_reason: None,
                inventory: Some(InventoryItem { validation_argv, worker_evidence, disposition: None }),
            });
        }
        let declared_here = std::mem::take(&mut seen);
        for InventoryDispositionUpdate { id, status, evidence, validation_receipt_id, worker_proof } in update.dispositions {
            let key = obligation_id(&id)?;
            if !valid_text(&evidence) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid evidence for {id:?}; no changes were made"));
            }
            let Some(requirement) = self.requirements.get_mut(&key) else {
                return Err(format!("unknown inventory ID {id:?}; no changes were made"));
            };
            let Some(item) = requirement.inventory.as_mut().filter(|_| requirement.superseded_reason.is_none()) else {
                return Err(format!("inventory ID {id:?} is not active; no changes were made"));
            };
            let worker_proof = match (&item.worker_evidence, status, worker_proof) {
                (Some(expected), InventoryStatus::Verified, Some(target))
                    if !declared_here.contains(&key) && validation_receipt_id.is_none() =>
                {
                    let proof = verified_worker_proof.as_ref()
                        .filter(|proof| proof.target == target && expected.matches(proof))
                        .ok_or_else(|| format!("inventory ID {id:?}: the current worker proof does not match the declared criterion; no changes were made"))?;
                    Some(proof.clone())
                }
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect | InventoryStatus::NotApplicable, _) =>
                    return Err(format!("inventory ID {id:?} requires a previously declared, independently checked worker proof to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite worker proof for this criterion or disposition; no changes were made")),
                _ => None,
            };
            match (&item.validation_argv, status, &validation_receipt_id) {
                (Some(expected), InventoryStatus::Verified, Some(call_id)) => {
                    let actual = validated_receipts.get(call_id)
                        .ok_or_else(|| format!("inventory ID {id:?} needs a successful native validation receipt owned by this thread; no changes were made"))?
                        .as_ref().map_err(|reason| format!("inventory ID {id:?}: {reason}; no changes were made"))?;
                    if actual != expected {
                        return Err(format!("inventory ID {id:?}: retained receipt workload does not match the criterion; no changes were made"));
                    }
                }
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect | InventoryStatus::NotApplicable, _) =>
                    return Err(format!("inventory ID {id:?} requires a matched native validation receipt to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite a validation receipt for this criterion or disposition; no changes were made")),
                _ => {}
            }
            requirement.status = match status {
                InventoryStatus::Verified | InventoryStatus::NoDefect | InventoryStatus::NotApplicable => StepStatus::Completed,
                InventoryStatus::Blocked | InventoryStatus::Unverified => StepStatus::Pending,
            };
            item.disposition = Some(InventoryDisposition { status, evidence, validation_receipt_id, worker_proof });
        }
        Ok(())
    }

    fn retain_input(&mut self, text: String, source: PlanInputReference) -> Result<(), serde_json::Error> {
        let bytes = serde_json::to_vec(&(&text, &source))?;
        let id = format!("pin-{}", hex::encode(Sha256::digest(bytes)));
        // Reusing the same input must not reopen finished work.
        self.requirements.entry(id).or_insert(PlanRequirement {
            text, status: StepStatus::Pending, source: Some(source), superseded_reason: None, inventory: None,
        });
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.requirements.is_empty()
            && self.step_requirements.is_empty()
            && self.step_identities.is_empty()
            && self.workflow.is_empty()
            && self.resolved_requirements.is_empty()
            && self.step_revisions.is_empty()
            && self.accepted_supersessions.is_empty()
            && self.legacy_metadata.is_empty()

    }

    pub fn compact_for_plan(&self, plan: &UpdatePlanArgs) -> Self {
        let mut compact = self.clone();
        let mut references = HashMap::<&str, usize>::new();
        for ids in self.step_requirements.values() {
            for id in ids {
                *references.entry(id).or_default() += 1;
            }
        }
        // Only omit entries that replay can reconstruct exactly. Never erase
        // inherited/orphaned scope or the input authorizing its retirement.
        for step in &plan.plan {
            let id = self.step_id(&step.step);
            if id == plan_step_id(&step.step)
                && self.step_requirements.get(&id)
                    .is_some_and(|ids| ids == std::slice::from_ref(&id))
                && references.get(id.as_str()) == Some(&1)
                && !self.accepted_supersessions.contains_key(&id)
                && self.requirements.get(&id).is_some_and(|requirement| {
                    requirement.text == step.step && requirement.status == step.status
                        && requirement.superseded_reason.is_none()
                        && requirement.source.is_none()
                })
            {
                compact.requirements.remove(&id);
                compact.step_requirements.remove(&id);
                compact.resolved_requirements.remove(&id);
            }
        }
        compact.workflow.clear();
        compact
    }


    /// Model-facing checklist identity; durable snapshots retain scope history.
    pub fn checklist_metadata(&self) -> Self {
        Self {
            step_identities: self.step_identities.clone(),
            workflow: self.workflow.clone(),
            step_revisions: self.step_revisions.clone(),


            ..Self::default()
        }
    }


    fn orphan(&self, id: &str) -> Option<&PlanRequirement> {
        self.requirements.get(id).filter(|requirement| {
            (requirement.status != StepStatus::Completed || requirement.superseded_reason.is_some())
                && !self.step_requirements.values().any(|ids| ids.iter().any(|mapped| mapped == id))
        })
    }

    fn revise(
        &mut self,
        previous_plan: Option<&UpdatePlanArgs>,
        steps: &[PlanStepArg],
        superseded: &[SupersededStep],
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
        // Executable workflow infrastructure remains retired; only scope and
        // checklist identities are restored here.
        self.workflow.clear();
        self.step_revisions
            .retain(|step_id, _| self.step_requirements.contains_key(step_id));
        // Carrying scope forward reactivates it, rather than leaving a retirement
        // proposal that restore could mistake for an invalid mapping.
        for id in self.step_requirements.values().flatten() {
            if let Some(requirement) = self.requirements.get_mut(id) {
                requirement.superseded_reason = None;
            }
            self.accepted_supersessions.remove(id);
        }
        for dropped in superseded {
            let ids = previous
                .get(&dropped.step_id)
                .cloned()
                .unwrap_or_else(|| vec![dropped.step_id.clone()]);
            for id in &ids {
                // A split requirement may still be represented by another step.
                if !self.step_requirements.values().any(|ids| ids.contains(id))
                    && let Some(requirement) = self.requirements.get_mut(id)
                {
                    requirement.superseded_reason = Some(dropped.reason.trim().to_string());
                }
            }
        }
    }

    fn update_statuses(&mut self, plan: &UpdatePlanArgs) {
        self.workflow.clear();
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
                    && requirement.source.is_none())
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

    fn from_plan(plan: Option<&UpdatePlanArgs>) -> Self {
        let mut lineage = Self::default();
        if let Some(plan) = plan {
            lineage.revise(
                None,
                &plan
                    .plan
                    .iter()
                    .map(|step| PlanStepArg {
                        step: step.step.clone(),
                        status: step.status,
                        continues: Vec::new(),
                    })
                    .collect::<Vec<_>>(),
                &[],
            );
        }
        lineage
    }

    /// Reconcile historical metadata with the owning checklist, retaining
    /// original obligations even when they are no longer mapped to a step.
    /// A partial lineage must not make a pending checklist appear resolved.
    fn reconcile_restored(mut self, plan: Option<&UpdatePlanArgs>) -> Self {
        self.legacy_metadata.clear();
        let Some(plan) = plan else {
            return self;
        };
        for ids in self.step_requirements.values_mut() {
            ids.retain(|id| self.requirements.contains_key(id));
        }
        self.revise(
            Some(plan),
            &plan
                .plan
                .iter()
                .map(|step| PlanStepArg {
                    step: step.step.clone(),
                    status: step.status,
                    continues: Vec::new(),
                })
                .collect::<Vec<_>>(),
            &[],
        );
        self.update_statuses(plan);
        self
    }
}

#[derive(Debug, Clone, Default)]
struct PlanState {
    plan: Option<UpdatePlanArgs>,
    lineage: PlanLineage,
    durably_published: bool,
    derived: std::sync::Arc<PlanDerived>,
    /// The sampling step that made every change since its fence was captured,
    /// each with a status-only effect on the checklist. Any other change clears it.
    sampling_owner: Option<std::sync::Arc<()>>,
    /// Exact closure accepted from the immediately preceding revision and still
    /// owned by this live state. Never reconstructed from rollout prose.
    last_closure: Option<[u8; 32]>,
    /// Revisions a caller can still hold from before host-authored delegation
    /// coverage, which it never observes. That coverage adds or settles
    /// inventory and input pins only: checklist rows, step IDs and step
    /// revisions are exactly as the caller read them. Any other change clears it.
    delegation_predecessors: Vec<String>,
}

/// Retain the caller's pre-delegation revision and a bounded tail of recent revisions.
const MAX_DELEGATION_PREDECESSORS: usize = 16;

/// Derived views share the immutable owner revision, never durable authority.
/// An update detaches this cache before changing either plan or lineage.
#[derive(Debug, Default)]
struct PlanDerived {
    revision: std::sync::OnceLock<String>,
    execution: std::sync::OnceLock<Option<PlanExecutionSnapshot>>,

}

/// Host-only sampling fence. Every actual change detaches the immutable owner;
/// identity also catches change-then-restore (ABA), without changing durable CAS.
/// The second identity names the capturing step: two steps that sampled the
/// same unchanged plan share the first and differ in this one.
#[derive(Debug, Clone)]
pub struct PlanSamplingRevision(std::sync::Arc<PlanDerived>, std::sync::Arc<()>);

impl PlanSamplingRevision {
    /// Whether both fences were captured by the same sampling step.
    pub fn same_step(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.1, &other.1)
    }

    /// The same plan observation without the capturing step's identity.
    pub fn without_step(&self) -> Self {
        Self(std::sync::Arc::clone(&self.0), std::sync::Arc::new(()))
    }
}

impl PlanState {
    fn revision(&self) -> &str {
        self.derived
            .revision
            .get_or_init(|| plan_revision_with_lineage(self.plan.as_ref(), &self.lineage))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanExecutionSnapshot {
    pub revision: String,
    /// Checklist and original obligations, excluding the model's explanation.
    pub progress_revision: String,
    pub obligations: PlanObligationSummary,
    /// Exact owner text for terminal diagnostics, including pinned obligations.
    pub requirement_texts: BTreeMap<String, String>,
    pub has_steps: bool,
    /// Historical claims. The acceptance owner must verify them against the live inputs.
    pub validation_receipts: std::sync::Arc<[PlanValidationReceipt]>,
    pub stale_validation_ids: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanValidationReceipt {
    pub obligation_id: String,
    pub requirement: String,
    pub argv: Vec<String>,
    pub artifact_id: String,
}

impl PlanExecutionSnapshot {
    /// Affect current acceptance only. Do not rewrite the published plan revision or
    /// erase the original disposition/receipt from the durable plan lineage.
    pub fn reopen_stale_validation(&mut self, receipt: &PlanValidationReceipt) {
        let Err(index) = self.obligations.unresolved.binary_search(&receipt.obligation_id) else {
            return;
        };
        self.obligations.completed -= 1;
        self.obligations.unresolved.insert(index, receipt.obligation_id.clone());
        self.requirement_texts.insert(receipt.obligation_id.clone(), receipt.requirement.clone());
        self.stale_validation_ids.insert(receipt.obligation_id.clone());
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStatusUpdate {
    index: Option<usize>,
    step_id: Option<String>,
    status: StepStatus,
}

/// Exactly one of plan, set, a nonempty pin or inventory is supplied.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanToolArgs {
    explanation: Option<String>,
    expected_revision: Option<String>,
    #[serde(skip)]
    pub sampling_revision: Option<PlanSamplingRevision>,
    #[serde(skip)]
    closure_scope: Option<(String, u64, u64)>,
    pub plan: Option<Vec<PlanStepArg>>,
    pub set: Option<Vec<PlanStatusUpdate>>,
    #[serde(default)]
    pub pin: Vec<PinnedRequirementArg>,
    pub inventory: Option<InventoryUpdate>,
    #[serde(skip)]
    pub validated_receipts: BTreeMap<String, Result<Vec<String>, String>>,
    #[serde(skip)]
    pub verified_worker_proof: Option<VerifiedPlanWorkerProof>,
    expected_step_revisions: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    pub superseded: Vec<SupersededStep>,
    #[serde(default)]
    pub scope_change_instructions: BTreeMap<String, String>,
    #[serde(default)]
    pub scope_change_refs: BTreeMap<String, PlanInputReference>,
    scope_change_reviewed_revision: Option<String>,
    #[serde(default)]
    resolve: Vec<String>,
    #[serde(skip)]
    pub scope_inputs: Option<PlanScopeInputs>,
    #[serde(skip)]
    pub anchor_work_input: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupersededStep {
    step_id: String,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanInputReference {
    input_id: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedRequirementArg {
    text: String,
    /// Omission binds to the latest authentic user text, not model prose.
    source: Option<PlanInputReference>,
}

/// Reconstructed only for pinning or a structural scope retirement. Never populated from
/// model arguments, rendered context, tool output, or inter-agent messages.
/// Native clarification receipts use their own host-assigned history identity.
#[derive(Debug, Default)]
pub struct PlanScopeInputs {
    latest: Option<String>,
    references: Vec<PlanInputReference>,
    history_reference_count: usize,
    revision: String,
    compacted: bool,
    initial_pins: Vec<PinnedRequirementArg>,
}

impl PlanScopeInputs {
    pub fn from_history(items: &[ResponseItem]) -> Self {
        Self::scan(items, None)
    }

    pub fn for_turn<'a>(items: impl IntoIterator<Item = &'a ResponseItem>, turn_id: &str) -> Self {
        Self::scan(items, Some(turn_id))
    }

    fn scan<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
        anchor_turn: Option<&str>,
    ) -> Self {
        let mut inputs = Self::default();
        let mut hash = Sha256::new();
        for item in items {
            if crate::compact::is_compaction_summary_item(item)
                || matches!(item, ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. })
            {
                inputs.compacted = true;
                // Omitted steering must not resurrect a pre-compaction reviewed
                // revision merely because the remaining input hashes match it.
                hash.update(b"compacted_scope_inputs");
                if let Some(id) = item.id() {
                    hash.update((id.len() as u64).to_le_bytes());
                    hash.update(id.as_bytes());
                } else if let Ok(bytes) = serde_json::to_vec(item) {
                    hash.update(Sha256::digest(bytes));
                }
            }
            if let Some(decision) = crate::user_decision::AcceptedUserDecision::from_item(item) {
                let Some(id) = item.id() else { continue };
                inputs.latest = Some(id.to_string());
                hash.update((id.len() as u64).to_le_bytes());
                hash.update(id.as_bytes());
                // Bind interpretation to the originating call and complete question,
                // not only an option label that can recur in unrelated requests.
                if let Ok(bytes) = serde_json::to_vec(&decision) {
                    hash.update(Sha256::digest(bytes));
                }
                for answer in decision.answers.values().flatten() {
                    if !answer.trim().is_empty() {
                        inputs.references.push(PlanInputReference {
                            input_id: id.to_string(),
                            sha256: hex::encode(Sha256::digest(answer.as_bytes())),
                        });
                    }
                }
                continue;
            }
            let ResponseItem::Message { id: Some(id), role, content, .. } = item else {
                continue;
            };
            if role != "user" || !crate::event_mapping::is_user_input_item_id(id) {
                continue;
            }
            inputs.latest = Some(id.to_string());
            if anchor_turn.is_none() {
                inputs.initial_pins.clear();
            }
            hash.update((id.len() as u64).to_le_bytes());
            hash.update(id.as_bytes());
            // Include non-text boundaries too: image-only steering invalidates
            // an interpretation of an earlier instruction.
            // Native user-input identity already establishes source authority.
            // Context-like wording cannot turn accepted user text into host context.
            for (index, part) in content.iter().enumerate() {
                if let codex_protocol::models::ContentItem::InputText { text } = part {
                    let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
                    hash.update(sha256.as_bytes());
                    if !text.trim().is_empty()
                        && !crate::event_mapping::is_image_presentation_wrapper(content, index)
                    {
                        let source = PlanInputReference {
                            input_id: id.to_string(),
                            sha256,
                        };
                        inputs.references.push(source.clone());
                        if anchor_turn.is_none_or(|turn_id| item.turn_id() == Some(turn_id)) {
                            inputs.initial_pins.push(PinnedRequirementArg {
                                text: text.clone(),
                                source: Some(source),
                            });
                        }
                    }
                }
            }
        }
        inputs.history_reference_count = inputs.references.len();
        inputs.revision = hex::encode(hash.finalize());
        inputs
    }

    /// Pins authenticated by the plan owner remain citeable after their source
    /// leaves the model window, but do not become the latest accepted input.
    fn include_retained_sources(&mut self, lineage: &PlanLineage) {
        let mut hash = Sha256::new();
        hash.update(self.revision.as_bytes());
        let mut added = false;
        for source in lineage.requirements.values().filter_map(|r| r.source.as_ref()) {
            if !self.references.contains(source) {
                self.references.push(source.clone());
                hash.update((source.input_id.len() as u64).to_le_bytes());
                hash.update(source.input_id.as_bytes());
                hash.update(source.sha256.as_bytes());
                added = true;
            }
        }
        if added {
            self.revision = hex::encode(hash.finalize());
        }
    }

    fn permits(&self, reference: &PlanInputReference, reviewed: Option<&str>) -> bool {
        let Some(index) = self.references.iter().position(|candidate| candidate == reference) else {
            return false;
        };
        // A replayed pin might share the ID of a truncated message still in the
        // window. Only a reference observed in history can be implicitly latest.
        // Retained native decisions still require review after any compaction.
        (index < self.history_reference_count
            && self.latest.as_deref() == Some(reference.input_id.as_str())
            && !(self.compacted && reference.input_id.starts_with("msg_user_decision_")))
            || reviewed == Some(self.revision.as_str())
    }

    fn latest_source(&self) -> Option<PlanInputReference> {
        self.references[..self.history_reference_count]
            .iter()
            .rev()
            .find(|reference| Some(&reference.input_id) == self.latest.as_ref())
            .cloned()
    }

    pub fn reconciliation_value(&self) -> serde_json::Value {
        serde_json::json!({
            "scope_change_refs": self.references,
            "scope_change_reviewed_revision": self.revision,
        })
    }

    fn reconciliation(&self) -> String {
        self.reconciliation_value().to_string()
    }
}

impl PlanToolArgs {
    pub fn bind_closure_scope(&mut self, turn_id: &str, intent_epoch: u64, mutation_revision: u64) {
        self.closure_scope = Some((turn_id.to_owned(), intent_epoch, mutation_revision));
    }

    /// Only exact, identity-addressed completion is eligible. Explanation is
    /// bound as payload, never used to identify scope or authorize completion.
    fn closure_fingerprint(&self, current: &PlanState) -> Option<[u8; 32]> {
        let expected_revision = self.expected_revision.as_ref()?;
        let scope = self.closure_scope.as_ref()?;
        let plan = current.plan.as_ref()?;
        if self.expected_step_revisions.is_some()
            || self.scope_change_reviewed_revision.is_some()
            || !self.superseded.is_empty()
            || !self.scope_change_instructions.is_empty()
            || !self.scope_change_refs.is_empty()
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
            (None, Some(inventory)) if inventory.required.is_empty()
                && !inventory.dispositions.is_empty()
                && inventory.dispositions.iter().all(|row| {
                    matches!(row.status, InventoryStatus::Verified
                        | InventoryStatus::NoDefect | InventoryStatus::NotApplicable)
                }) => {}
            _ => return None,
        }
        let binding = serde_json::to_vec(&(
            expected_revision, scope, &self.plan, &self.resolve, &self.inventory,
            &self.validated_receipts, &self.explanation,
        )).ok()?;
        Some(Sha256::digest(binding).into())
    }

    fn needs_scope_inputs(&self, current: &PlanState) -> bool {
        let previous = current.plan.as_ref();
        ((self.plan.is_some() || self.inventory.is_some()) && previous.is_none())
            || self.anchors_new_work(current)
            || !self.pin.is_empty() || !self.superseded.is_empty() || self.plan.as_ref().is_some_and(|plan| {
            (!self.scope_change_instructions.is_empty() || !self.scope_change_refs.is_empty())
                && (previous.is_none_or(|old| old.plan.len() != plan.len()
                    || old.plan.iter().zip(plan).any(|(old, new)| old.step != new.step))
                    || plan.iter().any(|step| !step.continues.is_empty()))
        })
    }

    fn anchors_new_work(&self, current: &PlanState) -> bool {
        self.anchor_work_input
            && (self.inventory.as_ref().is_some_and(|update| !update.required.is_empty())
                || self.plan.as_ref().zip(current.plan.as_ref()).is_some_and(|(plan, old)| {
                    old.plan.len() != plan.len()
                        || old.plan.iter().zip(plan).any(|(old, new)| {
                            // A row already carries its own lineage. A self-continuation
                            // in a retry or explicit resolve isn't a new work anchor.
                            old.step != new.step || old.status != new.status
                                || (!new.continues.is_empty() && {
                                    let own_id = current.lineage.step_id(&old.step);
                                    new.continues.iter().any(|id| *id != own_id)
                                })
                        })
                        || !self.superseded.is_empty()
                }))
    }
}

/// A submitted checklist step. `continues` names step IDs from the previous
/// plan whose unfinished obligations this step carries forward.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStepArg {
    pub step: String,
    pub status: StepStatus,
    #[serde(default)]
    continues: Vec<String>,
}



/// Persisted `update_plan` response shared by rendering and legacy history replay.
/// The plan field is required; display metadata may be absent in older histories.
#[derive(Serialize, Deserialize)]
pub struct PlanToolResponse {
    pub current_plan: UpdatePlanArgs,
    #[serde(default)]
    pub obligations: PlanObligationSummary,
    #[serde(default = "checklist_completion_authority")]
    pub completion_authority: String,
    #[serde(default, skip_serializing_if = "PlanLineage::is_empty")]
    pub lineage: PlanLineage,
    /// Model results project active lineage; durable snapshots retain history.
    #[serde(default = "complete_lineage")]
    pub lineage_complete: bool,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub step_ids: Vec<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub effect: String,
    #[serde(default)]
    pub no_progress: bool,
}

impl PlanToolResponse {
    /// A projection can borrow authority only from the same canonical revision.
    pub fn full_lineage_for(
        &self,
        plan: &UpdatePlanArgs,
        revision: Option<&str>,
    ) -> Option<PlanLineage> {
        if !self.lineage_complete || self.current_plan != *plan {
            return None;
        }
        let lineage = self.lineage.clone().reconcile_restored(Some(plan));
        // Authenticate the saved representation before retiring executable
        // workflow metadata. Compact snapshots need their reconstructible rows
        // restored, but their historical workflow still participates in CAS.
        let mut historical = lineage.clone();
        historical.workflow = self.lineage.workflow.clone();
        historical.legacy_metadata = self.lineage.legacy_metadata.clone();
        if let Some(revision) = revision
            && (self.revision != revision
                || (plan_revision_with_lineage(Some(plan), &lineage) != revision
                    && plan_revision_with_lineage(Some(plan), &self.lineage) != revision
                    && plan_revision_with_lineage(Some(plan), &historical) != revision
                    && legacy::revision(plan, &self.lineage).as_deref() != Some(revision)
                    && legacy::revision(plan, &historical).as_deref() != Some(revision)))
        {
            return None;
        }
        Some(lineage)
    }
}

fn complete_lineage() -> bool {
    true
}

pub fn checklist_completion_authority() -> String {
    "checklist_only".to_string()
}

fn plan_revision(plan: Option<&UpdatePlanArgs>) -> String {
    #[expect(
        clippy::expect_used,
        reason = "plan serialization contains only strings, vectors, options and unit enums"
    )]
    let bytes = serde_json::to_vec(&plan).expect("plan serializes");
    hex::encode(Sha256::digest(bytes))
}

pub fn plan_revision_with_lineage(
    plan: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
) -> String {
    if lineage.is_empty() || *lineage == PlanLineage::from_plan(plan) {
        return plan_revision(plan);
    }
    #[expect(
        clippy::expect_used,
        reason = "plan and lineage use derived JSON-compatible fields and string-keyed maps"
    )]
    let bytes = serde_json::to_vec(&(plan, lineage)).expect("plan serializes");
    hex::encode(Sha256::digest(bytes))
}

fn plan_step_id(step: &str) -> String {
    hex::encode(Sha256::digest(step.as_bytes()))[..16].to_string()
}

pub fn plan_response_from_tool_output(
    output: &FunctionCallOutputPayload,
) -> Option<PlanToolResponse> {
    if output.success == Some(false) {
        return None;
    }
    let FunctionCallOutputBody::Text(text) = &output.body else {
        return None;
    };
    let mut response = serde_json::from_str::<PlanToolResponse>(text).ok()?;
    let restored = response.lineage.clone().reconcile_restored(Some(&response.current_plan));
    // Compact model results omit lineage. They must not eclipse the durable
    // snapshot carrying the same revision's original scope and authorization.
    if !response.revision.is_empty()
        && response.revision != plan_revision_with_lineage(Some(&response.current_plan), &restored)
    {
        response.lineage_complete = false;
    }
    Some(response)
}

const PLAN_SNAPSHOT_PREFIX: &str = "<codex_plan_state_v1>\n";
const PLAN_SNAPSHOT_SUFFIX: &str = "\n</codex_plan_state_v1>";

/// Rollout-only metadata. Unlike ordinary tool output, this also survives
/// nested calls and cancellation after a state commit.
pub fn plan_snapshot_item(response: &serde_json::Value) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!("{PLAN_SNAPSHOT_PREFIX}{response}{PLAN_SNAPSHOT_SUFFIX}"),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

pub fn plan_snapshot_from_item(item: &ResponseItem) -> Option<PlanToolResponse> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    let json = text
        .strip_prefix(PLAN_SNAPSHOT_PREFIX)?
        .strip_suffix(PLAN_SNAPSHOT_SUFFIX)?;
    serde_json::from_str(json).ok()
}

/// Authoritative session-local checklist state.
#[derive(Debug, Default)]
pub struct PlanStore {
    current: Mutex<PlanState>,
    /// Orders durable publication and client notification without taking a workspace writer.
    publication: Mutex<()>,
}

/// Holds the existing plan lock across publication so revision validation and
/// the durable snapshot refer to the same update. Dropping it changes nothing.
pub struct StagedPlanUpdate<'a> {
    current: tokio::sync::MutexGuard<'a, PlanState>,
    next: Option<PlanState>,
    pub update: PlanStoreUpdate,
}

impl StagedPlanUpdate<'_> {
    /// Match only new completions of exact, accepted input. Other pins may
    /// summarize the source, and authorized supersession is not completion.
    pub fn newly_completed_exact_input_pins(&self) -> impl Iterator<Item = &str> {
        self.update.lineage.requirements.iter().filter_map(|(id, next)| {
            let source = next.source.as_ref()?;
            if next.status != StepStatus::Completed || next.superseded_reason.is_some()
                || self.current.lineage.requirements.get(id).is_some_and(|previous| {
                    previous.status == StepStatus::Completed && previous.superseded_reason.is_none()
                })
                || source.sha256 != hex::encode(Sha256::digest(next.text.as_bytes()))
            {
                return None;
            }
            Some(next.text.as_str())
        })
    }

    pub fn changed_step_states(&self) -> Vec<(String, StepStatus)> {
        self.current.plan.iter().flat_map(|old| old.plan.iter().zip(&self.update.current.plan))
            .filter(|(old, new)| old.status != new.status)
            .map(|(_, new)| (self.update.lineage.step_id(&new.step), new.status.clone())).collect()
    }

    pub fn needs_publication(&self) -> bool {
        match self.update.effect {
            PlanUpdateEffect::AlreadySatisfied => false,
            PlanUpdateEffect::NoOp => !self.current.durably_published,
            _ => true,
        }
    }

    pub fn snapshot_item(&self) -> ResponseItem {
        let PlanStoreUpdate { current, lineage, effect } = &self.update;
        plan_snapshot_item(&serde_json::json!(PlanToolResponse {
            current_plan: current.clone(),
            obligations: lineage.obligation_summary(current),
            completion_authority: checklist_completion_authority(),
            lineage: lineage.compact_for_plan(current),
            lineage_complete: true,
            revision: plan_revision_with_lineage(Some(current), lineage),
            step_ids: current.plan.iter().map(|step| lineage.step_id(&step.step)).collect(),
            message: "Plan updated".into(),
            effect: effect.as_str().into(),
            no_progress: false,
        }))
    }

    pub fn commit_published(mut self) -> PlanStoreUpdate {
        if let Some(next) = self.next.as_mut() {
            next.durably_published = true;
        } else {
            self.current.durably_published = true;
        }
        self.commit()
    }

    fn commit(mut self) -> PlanStoreUpdate {
        if let Some(next) = self.next {
            *self.current = next;
        }
        self.update
    }
}

impl PlanStore {
    pub async fn sampling_revision(&self) -> PlanSamplingRevision {
        PlanSamplingRevision(
            std::sync::Arc::clone(&self.current.lock().await.derived),
            std::sync::Arc::new(()),
        )
    }

    pub async fn publication_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.publication.lock().await
    }



    /// Merge authenticated pins into the same scope view returned by native
    /// clarification and checked by plan updates. Call under the history gate.
    pub async fn include_retained_input_sources(&self, inputs: &mut PlanScopeInputs) {
        inputs.include_retained_sources(&self.current.lock().await.lineage);
    }

    pub async fn tool_needs_scope_inputs(&self, args: &PlanToolArgs) -> bool {
        if args.set.is_some() {
            return false;
        }
        let current = self.current.lock().await;
        args.needs_scope_inputs(&current)
    }

    pub async fn snapshot(&self) -> Option<UpdatePlanArgs> {
        self.current.lock().await.plan.clone()
    }

    pub async fn execution_snapshot(&self) -> Option<PlanExecutionSnapshot> {
        let current = self.current.lock().await;
        current
            .derived
            .execution
            .get_or_init(|| {
                let plan = current.plan.as_ref()?;
                let fallback;
                let lineage = if current.lineage.requirements.is_empty() {
                    fallback = PlanLineage::from_plan(Some(plan));
                    &fallback
                } else {
                    &current.lineage
                };
                let obligations = lineage.obligation_summary(plan);
                let requirement_texts = obligations.unresolved.iter().filter_map(|id| {
                    lineage.requirements.get(id).map(|requirement| (id.clone(), requirement.text.clone()))
                }).collect();
                #[expect(clippy::expect_used, reason = "checklist and lineage serialize to JSON")]
                let progress_bytes = serde_json::to_vec(&(&plan.plan, lineage))
                    .expect("plan progress serializes");
                Some(PlanExecutionSnapshot {
                    revision: current.revision().to_string(),
                    progress_revision: hex::encode(Sha256::digest(progress_bytes)),
                    obligations,
                    requirement_texts,
                    has_steps: !plan.plan.is_empty(),
                    validation_receipts: lineage.completed_validation_receipts()
                        .map(|(id, requirement, argv, artifact_id)| PlanValidationReceipt {
                            obligation_id: id.to_string(),
                            requirement: requirement.text.clone(),
                            argv: argv.to_vec(),
                            artifact_id: artifact_id.to_string(),
                        })
                        .collect(),
                    stale_validation_ids: BTreeSet::new(),
                })
            })
            .clone()
    }


    pub async fn snapshot_with_lineage(&self) -> Option<(UpdatePlanArgs, PlanLineage)> {
        let current = self.current.lock().await;
        Some((current.plan.clone()?, current.lineage.clone()))
    }

    /// Replace checklist, lineage and input authority under the same owner lock.
    /// Missing trustworthy provenance must clear an old in-process register.
    pub async fn restore_reconstructed(
        &self,
        plan: Option<UpdatePlanArgs>,
        lineage: Option<PlanLineage>,

        items: &[ResponseItem],
    ) -> bool {
        let update_call_ids = items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::FunctionCall {
                    name,
                    namespace: None,
                    call_id,
                    ..
                } if name == "update_plan" => Some(call_id.as_str()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let restored = plan
            .map(|plan| (plan, lineage.unwrap_or_default()))
            .or_else(|| {
                items.iter().rev().find_map(|item| {
                    let ResponseItem::FunctionCallOutput {
                        call_id, output, ..
                    } = item
                    else {
                        return None;
                    };
                    if !update_call_ids.contains(call_id.as_str()) {
                        return None;
                    }
                    plan_response_from_tool_output(output)
                        .map(|response| (response.current_plan, response.lineage))
                })
            });
        let found = restored.is_some();
        let mut current = self.current.lock().await;
        *current = restored
            .map(|(plan, lineage)| {
                let lineage = lineage.reconcile_restored(Some(&plan));
                PlanState {
                    plan: Some(plan),
                    lineage,
                    durably_published: false,
                    derived: Default::default(),
                    sampling_owner: None,
                    last_closure: None,
                    delegation_predecessors: Vec::new(),
                }
            })
            .unwrap_or_default();

        found
    }

    /// A dispatch opens parent-owned coverage. Only the exact whole-batch
    /// export owner may record a native disposition, never an individual worker.
    pub async fn stage_delegation_coverage(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        completed_batch: Option<&str>,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let dispatch = serde_json::to_vec(&(turn_id, call_id))?;
        let id = format!("{DELEGATION_ID_PREFIX}{}", hex::encode(Sha256::digest(dispatch)));
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let current = self.current.lock().await;
        let mut next = current.clone();
        // Creating a plan here must not suppress the first-plan anchor for the
        // user's original scope, including parts not assigned to any worker.
        for pin in inputs.initial_pins {
            if let Some(source) = pin.source {
                next.lineage.retain_input(pin.text, source)?;
            }
        }
        let requirement = next.lineage.requirements.entry(key).or_insert_with(|| PlanRequirement {
            text: format!(
                "Reconcile delegation from call {call_id:?}: the parent still owns unassigned work and any work left by failed, partial, or canceled attempts."
            ),
            status: StepStatus::Pending,
            source: None,
            superseded_reason: None,
            inventory: Some(InventoryItem::default()),
        });
        // A provisional blocked or unverified disposition still leaves this
        // row open. A final export can settle it without rewriting a closed
        // disposition or an accepted supersession.
        if let Some(evidence) = completed_batch
            && requirement.status != StepStatus::Completed
            && requirement.superseded_reason.is_none()
            && let Some(item) = requirement.inventory.as_mut()
        {
            requirement.status = StepStatus::Completed;
            item.disposition = Some(InventoryDisposition {
                status: InventoryStatus::Verified,
                evidence: evidence.to_string(),
                validation_receipt_id: None,
                worker_proof: None,
            });
        }
        if next.lineage == current.lineage && current.durably_published {
            return Ok((id, None));
        }
        // The dispatching caller is not shown this revision. Keep the one it
        // holds usable for status-only progress instead of refusing that write
        // as stale and spending a model request on the retry.
        if next.lineage != current.lineage && current.plan.is_some() {
            let previous = current.revision().to_string();
            if !next.delegation_predecessors.contains(&previous) {
                if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                    // The first predecessor is the revision visible before
                    // this run of hidden updates. Never evict it for another
                    // hidden revision; any non-delegation edit resets the list.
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
        next.sampling_owner = None;
        next.last_closure = None;
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok((id, Some(StagedPlanUpdate { current, next: Some(next), update })))
    }

    /// Stage authentic steering with the existing obligation owner. The caller
    /// appends the input and resulting plan snapshot in the same history batch.
    pub async fn stage_steering(
        &self,
        inputs: PlanScopeInputs,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        let current = self.current.lock().await;
        let plan = current.plan.clone().unwrap_or_else(|| UpdatePlanArgs {
            explanation: None,
            plan: Vec::new(),
        });
        let mut next = current.clone();
        for pin in inputs.initial_pins {
            if let Some(source) = pin.source {
                next.lineage.retain_input(pin.text, source)?;
            }
        }
        if next.lineage == current.lineage {
            return Ok(None);
        }
        next.plan = Some(plan.clone());
        next.derived = Default::default();
        next.sampling_owner = None;
        next.last_closure = None;
        // Steering is new user scope, not delegation bookkeeping.
        next.delegation_predecessors.clear();
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok(Some(StagedPlanUpdate { current, next: Some(next), update }))
    }

    /// Prepare an update without publishing the plan or its revision.
    pub async fn stage_tool(&self, args: PlanToolArgs) -> Result<StagedPlanUpdate<'_>, String> {
        let guard = self.current.lock().await;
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
            verified_worker_proof,
            expected_step_revisions,
            superseded,
            scope_change_instructions,
            mut scope_change_refs,
            scope_change_reviewed_revision,
            resolve,
            scope_inputs,
            anchor_work_input: _,
        } = args;
        if usize::from(plan.is_some()) + usize::from(statuses.is_some())
            + usize::from(!pin.is_empty()) + usize::from(inventory.is_some()) != 1 {
            return Err("provide exactly one of plan, set, a nonempty pin or inventory; no changes were made".into());
        }
        if inventory.is_some() && !resolve.is_empty() {
            return Err("inventory reconciliation is separate from checklist resolve; no changes were made".into());
        }
        // A reviewed input revision authorizes nothing by itself: only pin
        // sources and structural retirement read it. Like a structural
        // replacement without retirement, set/resolve ignore a bare one
        // instead of failing a valid update into a full-plan retry.
        if plan.is_none() && (!superseded.is_empty() || !scope_change_instructions.is_empty()
            || !scope_change_refs.is_empty())
        {
            return Err("scope changes require a structural plan replacement; no changes were made".into());
        }
        let revision = guard.revision().to_string();
        let unchanged_since_sampling = sampling_revision
            .as_ref()
            .is_some_and(|sampled| std::sync::Arc::ptr_eq(&sampled.0, &guard.derived));
        // Status-only updates leave positions and step IDs where this sample
        // read them, so its own earlier ones do not make its later status
        // updates stale. Replacements and resolve keep the strict fence.
        let own_status_updates_only = sampling_revision
            .as_ref()
            .zip(guard.sampling_owner.as_ref())
            .is_some_and(|(sampled, owner)| std::sync::Arc::ptr_eq(&sampled.1, owner));
        if verified_worker_proof.is_some() && expected_revision.as_deref() != Some(revision.as_str()) {
            return Err(format!("worker proof requires the exact current plan revision {revision}; no changes were made"));
        }
        let missing_revision =
            (plan.is_some() || inventory.is_some())
                && guard.plan.is_some()
                && expected_revision.is_none()
                && !unchanged_since_sampling;
        // Only host delegation coverage separates this revision from the
        // current one, so the checklist the caller read is intact and its
        // status-only update is not stale. Replacements, pins, inventory and
        // resolve keep the strict fence.
        let delegation_only_since_expected = statuses.is_some()
            && resolve.is_empty()
            && expected_revision.as_ref().is_some_and(|expected| {
                guard.delegation_predecessors.contains(expected)
            });
        if missing_revision
            || (!resolve.is_empty() && expected_revision.is_none() && !unchanged_since_sampling)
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
                return Ok(StagedPlanUpdate { current: guard, next: None, update });
            }
            let mut reconciliation = serde_json::json!({
                "revision": revision,
                "current_plan": guard.plan,
                "step_ids": guard.plan.iter().flat_map(|plan| &plan.plan)
                    .map(|step| guard.lineage.step_id(&step.step)).collect::<Vec<_>>(),
                "lineage": guard.lineage.checklist_metadata(),
                "pinned_requirements": guard.lineage.pinned_requirements(),
                "completion_authority": checklist_completion_authority(),
            });
            let current_inventory = guard.lineage.inventory();
            if !current_inventory.is_empty() {
                reconciliation["inventory"] = serde_json::json!(current_inventory);
            }
            let reason = if !resolve.is_empty() && expected_revision.is_none() && !unchanged_since_sampling {
                "resolving original requirements requires expected_revision when no unchanged sampling fence is available"
            } else if missing_revision && inventory.is_some() {
                "inventory updates require expected_revision when the plan changed since sampling or no sampling fence is available"
            } else if missing_revision {
                "plan replacements require expected_revision when the plan changed since sampling or no sampling fence is available"
            } else {
                "stale plan revision"
            };
            return Err(format!(
                "{reason}; no changes were made. Reconcile against: {reconciliation}"
            ));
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
                expected_revision.is_some() || unchanged_since_sampling || own_status_updates_only,
                expected_step_revisions.as_ref(),
                &revision,
            )?)
        } else {
            None
        };
        if plan.is_none() && resolve.is_empty()
            && status_next
                .as_ref()
                .is_some_and(|next| guard.plan.as_ref() == Some(next))
        {
            let update = PlanStoreUpdate {
                current: status_next.ok_or("missing unchanged status update")?,
                effect: PlanUpdateEffect::NoOp,
                lineage: guard.lineage.clone(),
            };
            return Ok(StagedPlanUpdate {
                current: guard,
                next: None,
                update,
            });
        }
        let mut current = guard.clone();
        let mut lineage = current.lineage.clone();
        // Anchor a checklist to the authentic request, not to its summary.
        // A replacement can start new work after a plan persisted across turns.
        // Retirement still requires the existing scope-authorization path.
        if anchor_input && let Some(inputs) = &scope_inputs {
            for pinned in &inputs.initial_pins {
                if let Some(source) = &pinned.source {
                    lineage.retain_input(pinned.text.clone(), source.clone())
                        .map_err(|error| format!("could not identify accepted requirement: {error}"))?;
                }
            }
        }
        if !pin.is_empty() {
            let inputs = scope_inputs.as_ref().ok_or(
                "pinning requires authentic accepted user input; no changes were made"
            )?;
            for pinned in pin {
                if pinned.text.trim().is_empty() {
                    return Err("pinned requirement text cannot be empty; no changes were made".into());
                }
                let source = pinned.source.or_else(|| inputs.latest_source());
                let source = source.filter(|reference| inputs.permits(
                    reference, scope_change_reviewed_revision.as_deref(),
                )).ok_or_else(|| format!(
                    "pin source must cite authentic accepted user text, reconciled with later input; no changes were made. Available input provenance: {}",
                    inputs.reconciliation()
                ))?;
                lineage.retain_input(pinned.text, source)
                    .map_err(|error| format!("could not identify pinned requirement: {error}"))?;
            }
        }
        let inventory_changed = if let Some(inventory) = inventory {
            lineage.reconcile_inventory(inventory, &validated_receipts, verified_worker_proof)?;
            lineage != current.lineage
        } else {
            false
        };
        let next = if let Some(plan) = plan {
            let mut steps = HashSet::new();
            if plan.iter().any(|item| item.step.trim().is_empty()) {
                return Err("plan step cannot be empty".into());
            }
            if plan.iter().any(|item| !steps.insert(item.step.as_str())) {
                return Err(
                    "plan steps must have distinct text so their stable IDs are unambiguous".into(),
                );
            }
            let structural = current.plan.as_ref().is_none_or(|previous| {
                previous.plan.len() != plan.len()
                    || previous.plan.iter().zip(&plan).any(|(old, new)| old.step != new.step)
            }) || plan.iter().any(|step| !step.continues.is_empty()) || !superseded.is_empty();
            if structural {
                let explanation = account_for_removed_steps(
                    current.plan.as_ref(), &lineage, &plan, &superseded, explanation,
                )?;
                Self::authorize_scope_changes(
                    &lineage, &superseded, scope_change_instructions,
                    &mut scope_change_refs, scope_change_reviewed_revision.as_deref(),
                    scope_inputs.as_ref(),
                )?;
                let previous_requirements = lineage.step_requirements.clone();
                lineage.revise(current.plan.as_ref(), &plan, &superseded);
                for (step_id, reference) in scope_change_refs {
                    for id in previous_requirements.get(&step_id).cloned()
                        .unwrap_or_else(|| vec![step_id.clone()])
                    {
                        if !lineage.step_requirements.values().any(|ids| ids.contains(&id)) {
                            lineage.accepted_supersessions.insert(id, serde_json::json!(reference));
                        }
                    }
                }
                UpdatePlanArgs {
                    explanation,
                    plan: plan.into_iter().map(|item| PlanItemArg {
                        step: item.step, status: item.status,
                    }).collect(),
                }
            } else {
                if !superseded.is_empty() || !scope_change_instructions.is_empty()
                    || !scope_change_refs.is_empty()
                {
                    return Err("scope changes require a structural plan replacement; no changes were made".into());
                }
                UpdatePlanArgs {
                    explanation,
                    plan: plan.into_iter().map(|item| PlanItemArg {
                        step: item.step, status: item.status,
                    }).collect(),
                }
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
        for id in resolve {
            if lineage.requirements.get(&id).is_some_and(|r| r.inventory.is_some()) {
                return Err(format!("inventory ID {id:?} requires an explicit disposition; no changes were made"));
            }
            let mut descendants = next.plan.iter().filter(|step| {
                lineage.step_requirements.get(&lineage.step_id(&step.step))
                    .is_some_and(|ids| ids.contains(&id))
            });
            let pinned = lineage.requirements.get(&id).is_some_and(|r| r.source.is_some());
            if !lineage.requirements.contains_key(&id) || (descendants.next().is_none() && !pinned)
                || next.plan.iter().any(|step| {
                    step.status != StepStatus::Completed
                        && lineage.step_requirements.get(&lineage.step_id(&step.step))
                            .is_some_and(|ids| ids.contains(&id))
                })
            {
                return Err(format!("resolve requires a known pinned requirement or original requirement with descendants, and all descendant steps completed: {id}; no changes were made"));
            }
            lineage.resolved_requirements.insert(id.clone());
            if let Some(requirement) = lineage.requirements.get_mut(&id) {
                requirement.status = StepStatus::Completed;
                requirement.superseded_reason = None;
            }
            lineage.accepted_supersessions.remove(&id);
        }
        if let Some(previous) = &current.plan {
            let previous_steps = previous
                .plan
                .iter()
                .map(|step| (current.lineage.step_id(&step.step), step))
                .collect::<HashMap<_, _>>();
            for step in &next.plan {
                let id = lineage.step_id(&step.step);
                if previous_steps.get(&id).is_some_and(|old| {
                    *old != step
                        || current.lineage.step_requirements.get(&id)
                            != lineage.step_requirements.get(&id)
                }) {
                    let version = current
                        .lineage
                        .step_revisions
                        .get(&id)
                        .copied()
                        .unwrap_or_default();
                    lineage.step_revisions.insert(
                        id,
                        version
                            .checked_add(1)
                            .ok_or("plan step revision exhausted")?,
                    );
                }
            }
        }
        // Checklist equality does not imply graph equality: a retained pending
        // step can acquire a resolved requirement without changing any row.
        // Visible changes are normalized by commit; avoid aggregating twice.
        if current.plan.as_ref() == Some(&next) && current.lineage != lineage {
            lineage.update_statuses(&next);
        }
        let lineage_changed = current.lineage != lineage;
        if lineage_changed {
            current.derived = Default::default();
        }
        current.lineage = lineage;
        let mut update = Self::commit(&mut current, next);
        if (lineage_changed && update.effect == PlanUpdateEffect::NoOp)
            || (inventory_changed && update.effect == PlanUpdateEffect::StatusOnly)
        {
            update.effect = PlanUpdateEffect::StructuralRevision;
        }
        if !std::sync::Arc::ptr_eq(&current.derived, &guard.derived) {
            // Earlier revisions no longer describe this checklist.
            current.delegation_predecessors.clear();
            current.last_closure = closure.filter(|_| {
                guard.plan.as_ref().is_some_and(|prior| {
                    !guard.lineage.obligation_summary(prior).unresolved.is_empty()
                }) && update.lineage.obligation_summary(&update.current).unresolved.is_empty()
            });
            current.sampling_owner = sampling_revision
                .filter(|_| {
                    update.effect == PlanUpdateEffect::StatusOnly
                        && (unchanged_since_sampling || own_status_updates_only)
                })
                .map(|sampled| sampled.1);
        }
        Ok(StagedPlanUpdate {
            current: guard,
            next: Some(current),
            update,
        })
    }

    fn authorize_scope_changes(
        lineage: &PlanLineage,
        superseded: &[SupersededStep],
        instructions: BTreeMap<String, String>,
        references: &mut BTreeMap<String, PlanInputReference>,
        reviewed: Option<&str>,
        inputs: Option<&PlanScopeInputs>,
    ) -> Result<(), String> {
        if superseded.is_empty() && instructions.is_empty() && references.is_empty() {
            return Ok(());
        }
        let inputs = inputs.ok_or("scope retirement requires authentic accepted user input; no changes were made")?;
        for (id, text) in instructions {
            let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
            let reference = inputs.references.iter().rev().find(|reference| {
                reference.sha256 == sha256 && inputs.permits(reference, reviewed)
            }).ok_or_else(|| format!(
                "scope change must cite exact accepted user text, reconciled with later input; no changes were made. Available input provenance: {}",
                inputs.reconciliation()
            ))?;
            if references.get(&id).is_some_and(|existing| existing != reference) {
                return Err("conflicting scope change text and reference; no changes were made".into());
            }
            references.insert(id, reference.clone());
        }
        for (id, reference) in references.iter() {
            if !superseded.iter().any(|entry| &entry.step_id == id)
                || !inputs.permits(reference, reviewed)
            {
                return Err(format!(
                    "scope change references must name superseded entries and authentic accepted input, reconciled with later input; no changes were made. Available input provenance: {}",
                    inputs.reconciliation()
                ));
            }
        }
        for entry in superseded {
            if !references.contains_key(&entry.step_id) {
                return Err(format!(
                    "superseded {} requires scope_change_instructions or scope_change_refs citing user authorization; no changes were made. Available input provenance: {}",
                    entry.step_id, inputs.reconciliation()
                ));
            }
            if !lineage.step_requirements.contains_key(&entry.step_id)
                && lineage.orphan(&entry.step_id).is_none()
            {
                return Err(format!("unknown scope ID {}; no changes were made", entry.step_id));
            }
        }
        Ok(())
    }

    fn status_plan(
        current: &Option<UpdatePlanArgs>,
        lineage: &PlanLineage,
        updates: Vec<PlanStatusUpdate>,
        explanation: Option<String>,
        revision_checked: bool,
        expected_step_revisions: Option<&BTreeMap<String, u64>>,
        revision: &str,
    ) -> Result<UpdatePlanArgs, String> {
        let mut next = current
            .clone()
            .ok_or("create a plan before updating statuses")?;
        if updates.is_empty() {
            return Err("set must contain at least one status update".to_string());
        }
        // Positions change when the plan is revised; only a checked revision
        // or a sampling fence that saw nothing but its own status updates
        // proves an index refers to the plan the caller read.
        if !revision_checked && updates.iter().any(|update| update.index.is_some()) {
            return Err(format!(
                "index-based status updates require expected_revision once the plan changed since this sampling step began, other than by this step's own status updates; current revision is {revision}. Use step_id for stable addressing. When changing the status of a versioned step, also supply its current expected_step_revisions entry or expected_revision; an unchanged status may be idempotent. No changes were made."
            ));
        }
        let mut seen = HashSet::new();
        let mut activated = HashSet::new();
        let mut by_step_id = false;
        for update in updates {
            by_step_id |= update.step_id.is_some();
            let index = match (update.index, update.step_id.as_deref()) {
                (Some(index), None) => index,
                (None, Some(id)) => {
                    let matches = next
                        .plan
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| {
                            let current_id = lineage.step_id(&item.step);
                            current_id == id || (id.len() >= 8 && current_id.starts_with(id))
                        })
                        .map(|(index, _)| index)
                        .collect::<Vec<_>>();
                    if matches.len() != 1 {
                        let valid = next
                            .plan
                            .iter()
                            .map(|item| {
                                format!(
                                    "{}: {}",
                                    lineage.step_id(&item.step),
                                    quoted_step(&item.step)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        return Err(format!(
                            "unknown, too short, or ambiguous plan step ID {id}; use a full ID or a unique prefix of at least 8 characters. Current steps:\n{valid}\nNo changes were made."
                        ));
                    }
                    matches[0]
                }
                _ => return Err("provide exactly one of index or step_id per status update".into()),
            };
            if !seen.insert(index) {
                return Err(format!("duplicate plan index {index}"));
            }
            let item = next
                .plan
                .get_mut(index)
                .ok_or_else(|| format!("plan index {index} is out of range"))?;
            let id = lineage.step_id(&item.step);
            let version = lineage.step_revisions.get(&id).copied().unwrap_or_default();
            let expected = expected_step_revisions.and_then(|versions| versions.get(&id));
            if expected.is_some_and(|expected| *expected != version)
                || (!revision_checked
                    && version != 0
                    && expected.is_none()
                    && item.status != update.status)
            {
                return Err(format!(
                    "stale or missing step revision for {id}; current step revision is {version}. Supply expected_step_revisions or expected_revision. No changes were made"
                ));
            }
            if update.status == StepStatus::InProgress {
                activated.insert(index);
            }
            item.status = update.status;
        }
        let active = next
            .plan
            .iter()
            .enumerate()
            .filter(|(_, item)| item.status == StepStatus::InProgress)
            .map(|(index, item)| (index, lineage.step_id(&item.step), quoted_step(&item.step)))
            .collect::<Vec<_>>();
        if active.len() > 1 {
            // Never infer that the earlier step finished: completion is the
            // caller's claim. Name the conflict and the exact repair instead.
            return Err(in_progress_conflict(&active, &activated, by_step_id));
        }
        if explanation.is_some() {
            next.explanation = explanation;
        }
        Ok(next)
    }

    fn commit(current: &mut PlanState, next: UpdatePlanArgs) -> PlanStoreUpdate {
        let effect = match current.plan.as_ref() {
            None => PlanUpdateEffect::Initial,
            Some(previous) if previous == &next => PlanUpdateEffect::NoOp,
            Some(previous) if same_structure(previous, &next) => PlanUpdateEffect::StatusOnly,
            Some(_) => PlanUpdateEffect::StructuralRevision,
        };
        if effect != PlanUpdateEffect::NoOp {
            current.lineage.update_statuses(&next);
        }
        if effect != PlanUpdateEffect::NoOp {
            current.durably_published = false;
            current.derived = Default::default();
        }
        current.plan = Some(next.clone());
        PlanStoreUpdate {
            current: next,
            effect,
            lineage: current.lineage.clone(),
        }
    }

}

/// Whether two plans have the same steps in the same order, so that they differ
/// at most in statuses or explanation.
fn same_structure(left: &UpdatePlanArgs, right: &UpdatePlanArgs) -> bool {
    left.plan.len() == right.plan.len()
        && left
            .plan
            .iter()
            .zip(&right.plan)
            .all(|(left, right)| same_item_structure(left, right))
}

fn same_item_structure(left: &PlanItemArg, right: &PlanItemArg) -> bool {
    left.step == right.step
}



fn account_for_removed_steps(
    previous: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    next: &[PlanStepArg],
    superseded: &[SupersededStep],
    explanation: Option<String>,
) -> Result<Option<String>, String> {
    let previous_steps = previous
        .into_iter()
        .flat_map(|plan| &plan.plan)
        .map(|item| (lineage.step_id(&item.step), item))
        .collect::<Vec<_>>();
    let previous_by_id = previous_steps
        .iter()
        .map(|(id, item)| (id.as_str(), *item))
        .collect::<HashMap<_, _>>();
    let retained = next
        .iter()
        .map(|item| item.step.as_str())
        .collect::<HashSet<_>>();
    let mut continued = HashSet::new();
    for item in next {
        for id in &item.continues {
            if lineage.requirements.get(id).is_some_and(|r| r.inventory.is_some()) {
                return Err(format!("inventory ID {id:?} cannot be carried by a checklist row; no changes were made"));
            }
            if !previous_by_id.contains_key(id.as_str()) && lineage.orphan(id).is_none() {
                return Err(format!(
                    "step {} continues unknown step or unresolved orphan ID {id}; use step_ids or lineage from the previous result. No changes were made.",
                    quoted_step(&item.step)
                ));
            }
            continued.insert(id.as_str());
        }
    }
    let mut dropped = HashSet::new();
    let mut records = Vec::new();
    for entry in superseded {
        if let Some(orphan) = lineage.orphan(&entry.step_id) {
            let reason = entry.reason.trim();
            if reason.is_empty()
                || !dropped.insert(entry.step_id.as_str())
                || continued.contains(entry.step_id.as_str())
            {
                return Err("an orphan must be continued or superseded with one non-empty reason, not both; no changes were made".into());
            }
            records.push(format!(
                "Proposed supersession (unverified) {}: {reason}",
                quoted_step(&orphan.text)
            ));
            continue;
        }
        let Some(original) = previous_by_id.get(entry.step_id.as_str()) else {
            return Err(format!(
                "superseded names unknown step ID {}; no changes were made",
                entry.step_id
            ));
        };
        if original.status == StepStatus::Completed || retained.contains(original.step.as_str()) {
            return Err(format!(
                "superseded applies only to unfinished steps this revision removes, not {}; no changes were made",
                quoted_step(&original.step)
            ));
        }
        let reason = entry.reason.trim();
        if reason.is_empty() || !dropped.insert(entry.step_id.as_str()) {
            return Err(format!(
                "each superseded step needs exactly one non-empty reason; check {}. No changes were made.",
                entry.step_id
            ));
        }
        records.push(format!(
            "Proposed supersession (unverified) {}: {reason}",
            quoted_step(&original.step)
        ));
    }
    let unaccounted = previous_steps
        .iter()
        .filter(|(id, item)| {
            item.status != StepStatus::Completed
                && !retained.contains(item.step.as_str())
                && !continued.contains(id.as_str())
                && !dropped.contains(id.as_str())
        })
        .map(|(id, item)| format!("{id} {}", quoted_step(&item.step)))
        .collect::<Vec<_>>();
    if !unaccounted.is_empty() {
        return Err(format!(
            "every unfinished step a plan revision removes must be carried forward or superseded; no changes were made. Unaccounted: {}. Add its step ID to `continues` on the step that carries its remaining obligations, or list it in `superseded` with the user-authorized reason.",
            unaccounted.join("; ")
        ));
    }
    if records.is_empty() {
        return Ok(explanation);
    }
    let mut stored = explanation
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    for record in records {
        if !stored.is_empty() {
            stored.push('\n');
        }
        stored.push_str(&record);
    }
    Ok(Some(stored))
}

pub fn quoted_step(step: &str) -> String {
    const MAX_CHARS: usize = 80;
    let mut text = step.chars().take(MAX_CHARS).collect::<String>();
    if step.chars().nth(MAX_CHARS).is_some() {
        text.push_str("...");
    }
    format!("{text:?}")
}

/// Explains a status update that would leave several steps `in_progress`.
/// A bare rule statement sent callers into repeated rejected updates, so name
/// each active step and show the single-call repair.
fn in_progress_conflict(
    active: &[(usize, String, String)],
    activated: &HashSet<usize>,
    by_step_id: bool,
) -> String {
    let keep = active
        .iter()
        .map(|(index, _, _)| *index)
        .find(|index| activated.contains(index))
        .or_else(|| active.first().map(|(index, _, _)| *index));
    let mut steps = Vec::with_capacity(active.len());
    let mut repair = Vec::with_capacity(active.len());
    for (index, id, step) in active {
        let origin = if activated.contains(index) {
            "set by this call"
        } else {
            "already in_progress"
        };
        steps.push(format!("index {index} {step} (step_id {id}, {origin})"));
        let status = if Some(*index) == keep {
            "in_progress"
        } else if activated.contains(index) {
            "pending"
        } else {
            "completed"
        };
        let address = if by_step_id {
            format!("\"step_id\":\"{id}\"")
        } else {
            format!("\"index\":{index}")
        };
        repair.push(format!("{{{address},\"status\":\"{status}\"}}"));
    }
    format!(
        "update_plan permits at most one in_progress step at a time; no changes were made. In progress after this update: {}. In the same call, mark each other step completed if it is finished or pending to pause it, for example \"set\":[{}]",
        steps.join("; "),
        repair.join(",")
    )
}
