use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;

#[path = "plan_store_legacy.rs"]
mod legacy;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanUpdateEffect {
    Initial,
    StructuralRevision,
    StatusOnly,
    ExplanationOnly,
    NoOp,
    AlreadySatisfied,
}

impl PlanUpdateEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::StructuralRevision => "structural_revision",
            // Keep the existing wire effect and use no_progress to separate an
            // explanation edit that leaves all rows and obligations unchanged.
            Self::StatusOnly | Self::ExplanationOnly => "status_only",
            Self::NoOp => "no_op",
            Self::AlreadySatisfied => "already_satisfied",
        }
    }

    pub fn is_no_progress(self) -> bool {
        matches!(self, Self::ExplanationOnly | Self::NoOp | Self::AlreadySatisfied)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStoreUpdate {
    pub current: UpdatePlanArgs,
    pub effect: PlanUpdateEffect,
    pub lineage: Arc<PlanLineage>,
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
    /// A missing part of the original ledger is not a completed obligation.
    /// Its only durable encoding is the v2 record's explicit completeness bit.
    #[serde(skip)]
    lineage_gap: bool,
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

const PLAN_LINEAGE_GAP_ID: &str = "plan-lineage-unverified";
const PLAN_LINEAGE_GAP_TEXT: &str =
    "Original plan lineage is incomplete; recover the missing durable history before relying on checklist completion.";

const INVENTORY_ID_PREFIX: &str = "inventory:";
const DELEGATION_ID_PREFIX: &str = "host-delegation-";
const APPROVED_PLAN_ID_PREFIX: &str = "approved-plan:";

pub const SCOPE_REDUCTION_QUESTION_PREFIX: &str = "kd4_scope_reduction_";
const KEEP_SCOPE_LABEL: &str = "Keep original scope";
const APPROVE_REDUCTION_LABEL: &str = "Approve scope reduction";
const APPROVE_REDUCTION_INDEX: u32 = 1;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScopeReductionReceipt {
    source: PlanInputReference,
    question_id: String,
}

fn scope_reduction_question_id(
    revision: &str,
    selectors: &BTreeSet<String>,
    targets: &BTreeMap<String, String>,
) -> String {
    format!("{SCOPE_REDUCTION_QUESTION_PREFIX}{}", digest_plan_wire(&(
        "explicit_scope_reduction_v1", revision, selectors, targets,
    )))
}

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
    // The typed follow-up owner, not model-supplied inventory evidence,
    // settles this row. Persist before accepting the mailbox side effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_followup: bool,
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

impl InventoryStatus {
    fn closes(self) -> bool {
        matches!(self, Self::Verified | Self::NoDefect)
    }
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
    fn authorized_supersession(&self, id: &str) -> Option<&serde_json::Value> {
        let value = self.accepted_supersessions.get(id)?;
        // Legacy free-text input references never proved a structured decision.
        let receipt = ScopeReductionReceipt::deserialize(value).ok()?;
        (receipt.source.input_id.starts_with("msg_user_decision_")
            && receipt.question_id.strip_prefix(SCOPE_REDUCTION_QUESTION_PREFIX).is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            }))
            .then_some(value)
    }

    fn requirement_completed(requirement: &PlanRequirement) -> bool {
        requirement.status == StepStatus::Completed
            && requirement.superseded_reason.is_none()
            && !requirement.inventory.as_ref().and_then(|item| item.disposition.as_ref())
                .is_some_and(|disposition| disposition.status == InventoryStatus::NotApplicable)
    }

    fn reduction_targets(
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

    /// Summary prose is not a transition. Only the checklist owner can retire
    /// an identified or unambiguous legacy anchor, including authorized supersession.
    pub fn compaction_anchor_closed(&self, anchor: &str, superseded: bool) -> bool {
        let anchor = anchor.trim().trim_start_matches("- ").trim();
        let (id, requirement) = if anchor.starts_with('[') {
            let Some((id, text)) = anchor.strip_prefix('[').and_then(|rest| rest.split_once(']')) else {
                return false;
            };
            let Some(requirement) = self.requirements.get(id) else {
                return false;
            };
            if text.trim() != requirement.text.trim() {
                return false;
            }
            (id, requirement)
        } else {
            // Older checkpoints did not carry IDs. Match only unique text
            // after trimming display whitespace; never guess between requirements
            // or accept summary prose as a completion/scope-change transition.
            let mut matches = self.requirements.iter()
                .filter(|(_, requirement)| requirement.text.trim() == anchor);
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
                    && self.authorized_supersession(id).is_some()
            } else {
                Self::requirement_completed(requirement)
            }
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
            if requirement.superseded_reason.is_some()
                && self.authorized_supersession(id).is_some()
            {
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
            let superseded = requirement.superseded_reason.is_some();
            let closed = if superseded {
                self.authorized_supersession(id).is_some()
            } else {
                Self::requirement_completed(requirement)
            };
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
        self.requirements.iter().filter_map(|(id, requirement)| {
            if id.starts_with(APPROVED_PLAN_ID_PREFIX) {
                return None;
            }
            let source = requirement.source.as_ref()?;
            let state = if requirement.superseded_reason.is_some()
                && self.authorized_supersession(id).is_some()
            {
                "superseded"
            } else if requirement.superseded_reason.is_some() {
                "pending"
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
        self.requirements
            .iter()
            .filter_map(|(id, requirement)| {
                let item = requirement.inventory.as_ref()?;
                let external_id = id.strip_prefix(INVENTORY_ID_PREFIX)?;
                Some((external_id, self.render_inventory_row(id, requirement, item)))
            })
            .collect()
    }

    /// Select the rows for a targeted direct receipt before rendering their evidence.
    /// The boolean is true only when at least one real inventory row was omitted.
    pub fn direct_inventory(
        &self,
        required: &BTreeSet<String>,
        dispositions: &BTreeSet<String>,
    ) -> (BTreeMap<&str, serde_json::Value>, bool) {
        // An empty status selection must still recover host delegation coverage.
        if required.is_empty()
            && dispositions.is_empty()
            && self
                .inventory_entries(&format!("{INVENTORY_ID_PREFIX}{DELEGATION_ID_PREFIX}"))
                .next()
                .is_some()
        {
            return (self.inventory(), false);
        }

        let targets =
            required
                .iter()
                .map(|id| self.inventory_entry(id))
                .chain(dispositions.iter().map(|id| {
                    // A qualified name wins only if it denotes an actual inventory row.
                    // Otherwise the request used the prefix as part of its external ID.
                    id.strip_prefix(INVENTORY_ID_PREFIX)
                        .and_then(|external| self.inventory_entry(external))
                        .or_else(|| self.inventory_entry(id))
                }));
        let mut selected = BTreeMap::new();
        for (id, requirement, item) in targets.flatten() {
            selected
                .entry(Self::inventory_external_id(id))
                .or_insert_with(|| self.render_inventory_row(id, requirement, item));
        }
        // The selected rows are distinct members of the full view. Look only
        // for one more inventory row, rather than counting the whole history.
        let omitted = self
            .inventory_entries(INVENTORY_ID_PREFIX)
            .nth(selected.len())
            .is_some();
        (selected, omitted)
    }

    fn inventory_entries<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a PlanRequirement, &'a InventoryItem)> {
        use std::ops::Bound::{Included, Unbounded};
        self.requirements
            .range::<str, _>((Included(prefix), Unbounded))
            .map_while(move |(id, row)| id.starts_with(prefix).then_some((id.as_str(), row)))
            .filter_map(|(id, row)| Some((id, row, row.inventory.as_ref()?)))
    }

    fn inventory_entry(
        &self,
        external_id: &str,
    ) -> Option<(&str, &PlanRequirement, &InventoryItem)> {
        let (id, row) = self
            .requirements
            .get_key_value(&format!("{INVENTORY_ID_PREFIX}{external_id}"))?;
        Some((id.as_str(), row, row.inventory.as_ref()?))
    }

    fn inventory_external_id(id: &str) -> &str {
        // Inventory iterators and lookups only return keys with this prefix.
        &id[INVENTORY_ID_PREFIX.len()..]
    }

    fn render_inventory_row(
        &self,
        id: &str,
        requirement: &PlanRequirement,
        item: &InventoryItem,
    ) -> serde_json::Value {
        let mut row = serde_json::json!({"requirement": requirement.text});
        if let Some(identity) = &item.validation_argv {
            row["validation_argv"] = serde_json::json!(identity);
        }
        if let Some(requirement) = &item.worker_evidence {
            row["worker_evidence"] = serde_json::json!(requirement);
        }
        if let Some(reference) = self.authorized_supersession(id) {
            row["disposition"] = serde_json::json!({
                "status": "superseded", "evidence": requirement.superseded_reason, "source": reference,
            });
        } else if let Some(disposition) = &item.disposition {
            row["disposition"] = serde_json::json!(disposition);
        }
        row
    }

    fn existing_inventory_key(requirements: &BTreeMap<String, PlanRequirement>, id: &str) -> Result<String, String> {
        let full = id.strip_prefix(INVENTORY_ID_PREFIX)
            .filter(|_| requirements.get(id).is_some_and(|row| row.inventory.is_some()));
        let external = full.unwrap_or(id);
        if external.is_empty() || external.len() > 128
            || external.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
        {
            return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
        }
        Ok(if full.is_some() { id.to_owned() } else { format!("{INVENTORY_ID_PREFIX}{id}") })
    }

    fn reconcile_inventory(
        &mut self, update: InventoryUpdate,
        validated_receipts: &BTreeMap<String, Result<Vec<String>, String>>,
        verified_worker_proofs: &[VerifiedPlanWorkerProof],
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
        let mut declared_here = HashSet::new();
        for InventoryEntry { id, requirement, validation_argv, worker_evidence } in update.required {
            if id.starts_with(DELEGATION_ID_PREFIX) {
                return Err("host delegation inventory IDs are registered by the harness; no changes were made".into());
            }
            let key = obligation_id(&id)?;
            if id.starts_with(INVENTORY_ID_PREFIX) && !self.requirements.contains_key(&key) {
                return Err("external inventory IDs must not use the reserved inventory: prefix; no changes were made".into());
            }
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
            declared_here.insert(key.clone());
            self.requirements.insert(key, PlanRequirement {
                text: requirement,
                status: StepStatus::Pending,
                source: None,
                superseded_reason: None,
                inventory: Some(InventoryItem { validation_argv, worker_evidence, ..Default::default() }),
            });
        }
        seen.clear();
        for InventoryDispositionUpdate { id, status, evidence, validation_receipt_id, worker_proof } in update.dispositions {
            let key = Self::existing_inventory_key(&self.requirements, &id)?;
            if !valid_text(&evidence) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid evidence for {id:?}; no changes were made"));
            }
            let retired = self.authorized_supersession(&key).is_some();
            let Some(requirement) = self.requirements.get_mut(&key) else {
                return Err(format!("unknown inventory ID {id:?}; no changes were made"));
            };
            let Some(item) = requirement.inventory.as_mut().filter(|_| !retired) else {
                return Err(format!("inventory ID {id:?} is not active; no changes were made"));
            };
            if item.native_followup && (status.closes() || requirement.status == StepStatus::Completed) {
                return Err(format!("inventory ID {id:?}: exact native follow-up settlement is owner-managed; no changes were made"));
            }
            let worker_proof = match (&item.worker_evidence, status, worker_proof) {
                (Some(expected), InventoryStatus::Verified, Some(target))
                    if !declared_here.contains(&key) && validation_receipt_id.is_none() =>
                {
                    let proof = verified_worker_proofs.iter()
                        .find(|proof| proof.target == target && expected.matches(proof))
                        .ok_or_else(|| format!("inventory ID {id:?}: the current worker proof does not match the declared criterion; no changes were made"))?;
                    Some(proof.clone())
                }
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect, _) =>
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
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect, _) =>
                    return Err(format!("inventory ID {id:?} requires a matched native validation receipt to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite a validation receipt for this criterion or disposition; no changes were made")),
                _ => {}
            }
            // Re-observing work can settle a legacy unapproved retirement;
            // it cannot alter an accepted current user decision.
            requirement.superseded_reason = None;
            requirement.status = match status {
                InventoryStatus::Verified | InventoryStatus::NoDefect => StepStatus::Completed,
                InventoryStatus::NotApplicable | InventoryStatus::Blocked | InventoryStatus::Unverified => StepStatus::Pending,
            };
            item.disposition = Some(InventoryDisposition { status, evidence, validation_receipt_id, worker_proof });
        }
        Ok(())
    }

    fn input_id(text: &str, source: &PlanInputReference) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(&(text, source))?;
        Ok(format!("pin-{}", hex::encode(Sha256::digest(bytes))))
    }

    fn retain_input(&mut self, text: String, source: PlanInputReference) -> Result<(), serde_json::Error> {
        let id = Self::input_id(&text, &source)?;
        self.retain_identified_input(id, text, source);
        Ok(())
    }

    fn retain_identified_input(&mut self, id: String, text: String, source: PlanInputReference) {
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

    /// Model-facing checklist identity; durable snapshots retain scope history.
    pub fn checklist_metadata(&self) -> Self {
        Self {
            step_identities: self.step_identities.clone(),
            workflow: self.workflow.clone(),
            step_revisions: self.step_revisions.clone(),


            ..Self::default()
        }
    }


    fn orphan(&self, id: &str, mapped: &HashSet<&str>) -> Option<&PlanRequirement> {
        self.requirements.get(id).filter(|requirement| {
            !Self::requirement_completed(requirement)
                && self.authorized_supersession(id).is_none()
                && !mapped.contains(id)
        })
    }

    fn revise(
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
        // Executable workflow infrastructure remains retired; only scope and
        // checklist identities are restored here.
        self.workflow.clear();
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
            );
        }
        lineage
    }

    /// d49's acceptance ledger was separate from checklist lineage. Preserve
    /// each original criterion (including the historical evidence contract)
    /// instead of confusing retired execution machinery with retired work.
    fn migrate_legacy_acceptance(&mut self, metadata: &BTreeMap<String, serde_json::Value>) {
        // Process the active version first. A reactivated obligation is not
        // completed just because a copy appears in the historical archive.
        for (field, archived) in [("acceptance", false), ("acceptance_history", true)] {
            let Some(raw) = metadata.get(field) else { continue };
            let Some(rows) = raw.as_object() else {
                self.lineage_gap = true;
                continue;
            };
            for (old_id, row) in rows {
                let Some(original) = row.get("text").and_then(serde_json::Value::as_str) else {
                    self.lineage_gap = true;
                    continue;
                };
                let (Some(method), Some(origin)) = (row.get("requirement"), row.get("origin")) else {
                    self.lineage_gap = true;
                    continue;
                };
                let id = format!("legacy-acceptance:{}", digest_plan_wire(&(old_id, origin)));
                // Only an actual historical verified-final archival completed
                // the criterion. Retirement formerly accepted free-form text.
                let completed = archived && row.get("retired_by").is_none_or(serde_json::Value::is_null)
                    && row.get("evidence_ref").and_then(serde_json::Value::as_str)
                        .is_some_and(|reference| !reference.is_empty());
                let text = format!("{original}\nOriginal evidence contract ({old_id}): {method}");
                self.requirements.entry(id).or_insert(PlanRequirement {
                    text,
                    status: if completed { StepStatus::Completed } else { StepStatus::Pending },
                    source: None,
                    superseded_reason: None,
                    inventory: None,
                });
            }
        }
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
        );
        self.update_statuses(plan);
        self
    }
}

fn mapped_requirement_ids(step_requirements: &BTreeMap<String, Vec<String>>) -> HashSet<&str> {
    step_requirements.values().flatten().map(String::as_str).collect()
}

#[derive(Debug, Clone, Default)]
struct PlanState {
    plan: Option<UpdatePlanArgs>,
    lineage: Arc<PlanLineage>,
    durably_published: bool,
    history_head: Option<String>,
    lineage_digest: LineageDigest,
    legacy_revision: Option<(String, String)>,
    derived: std::sync::Arc<PlanDerived>,
    /// The sampling step that made every change since its fence was captured,
    /// each with a status-only effect on the checklist, ignoring hidden delegation coverage.
    sampling_owner: Option<std::sync::Arc<()>>,
    /// Changes on every visible edit, but not on hidden delegation coverage.
    checklist_observation: std::sync::Arc<()>,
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
    // The execution projection excludes description changes. Its full CAS
    // revision is filled from the current owner when returning the snapshot.
    execution: std::sync::Arc<std::sync::OnceLock<Option<PlanExecutionSnapshot>>>,

}

/// Host-only sampling fence. Every actual change detaches the immutable owner;
/// identity also catches change-then-restore (ABA), without changing durable CAS.
/// The second identity names the capturing step: two steps that sampled the
/// same unchanged plan share the first and differ in this one.
#[derive(Debug, Clone)]
pub struct PlanSamplingRevision {
    state: std::sync::Arc<PlanDerived>,
    step: std::sync::Arc<()>,
    checklist: std::sync::Arc<()>,
}

impl PlanSamplingRevision {
    /// Whether both fences were captured by the same sampling step.
    pub fn same_step(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.step, &other.step)
    }

    /// The same plan observation without the capturing step's identity.
    pub fn without_step(&self) -> Self {
        Self {
            step: std::sync::Arc::new(()),
            ..self.clone()
        }
    }
}

impl PlanState {
    fn revision(&self) -> &str {
        self.derived
            .revision
            .get_or_init(|| self.lineage_digest.revision(self.plan.as_ref(), !self.lineage.lineage_gap))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanExecutionSnapshot {
    pub revision: String,
    /// Checklist and original obligations, excluding the model's explanation.
    pub progress_revision: String,
    pub obligations: Arc<PlanObligationSummary>,
    /// Exact owner text for terminal diagnostics, including pinned obligations.
    pub requirement_texts: Arc<BTreeMap<String, String>>,
    /// Original authenticated inputs (including approved-plan rows), not model paraphrases.
    pub original_input_sources: Arc<BTreeMap<String, PlanInputReference>>,
    /// IDs explicitly completed by the owner, excluding retired scope.
    pub completed_requirement_ids: Arc<BTreeSet<String>>,
    pub retired_requirement_ids: Arc<BTreeSet<String>>,
    pub has_steps: bool,
    /// Historical claims. The acceptance owner must verify them against the live inputs.
    pub validation_receipts: std::sync::Arc<[PlanValidationReceipt]>,
    pub stale_validation_ids: BTreeSet<String>,
    /// Observed rejection reasons only; not serialized as new plan authority.
    pub stale_validation_reasons: BTreeMap<String, &'static str>,
    pub changed_validation_dependencies: BTreeSet<String>,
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
        let obligations = Arc::make_mut(&mut self.obligations);
        obligations.completed -= 1;
        obligations.unresolved.insert(index, receipt.obligation_id.clone());
        Arc::make_mut(&mut self.requirement_texts)
            .insert(receipt.obligation_id.clone(), receipt.requirement.clone());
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

/// One checklist action, or explicit resolution against the current stored checklist.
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
    pub verified_worker_proofs: Vec<VerifiedPlanWorkerProof>,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanInputReference {
    input_id: String,
    sha256: String,
}

impl PlanInputReference {
    pub fn input_id(&self) -> &str {
        &self.input_id
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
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
    reduction: Option<ScopeReductionReceipt>,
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
                inputs.reduction = None;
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
                inputs.reduction = None;
                if let [question] = decision.questions.as_slice()
                    && question.id.starts_with(SCOPE_REDUCTION_QUESTION_PREFIX)
                    && decision.selected_option_indexes.get(&question.id) == Some(&APPROVE_REDUCTION_INDEX)
                    && decision.answers.get(&question.id).is_some_and(|answer| {
                        matches!(answer.as_slice(), [label] if label == APPROVE_REDUCTION_LABEL)
                    })
                {
                    inputs.reduction = Some(ScopeReductionReceipt {
                        source: PlanInputReference {
                            input_id: id.to_string(),
                            sha256: hex::encode(Sha256::digest(APPROVE_REDUCTION_LABEL.as_bytes())),
                        },
                        question_id: question.id.clone(),
                    });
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
            inputs.reduction = None;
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
        let mut sources = lineage.requirements.values().filter_map(|r| r.source.as_ref()).peekable();
        if sources.peek().is_none() {
            return;
        }
        let retained = {
            let mut seen = self.references.iter().collect::<HashSet<_>>();
            sources.filter(|source| seen.insert(*source)).collect::<Vec<_>>()
        };
        if retained.is_empty() {
            return;
        }
        let mut hash = Sha256::new();
        hash.update(self.revision.as_bytes());
        for source in retained {
            self.references.push(source.clone());
            hash.update((source.input_id.len() as u64).to_le_bytes());
            hash.update(source.input_id.as_bytes());
            hash.update(source.sha256.as_bytes());
        }
        self.revision = hex::encode(hash.finalize());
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
        let mut result = serde_json::json!({
            "scope_change_refs": self.references,
            "scope_change_reviewed_revision": self.revision,
        });
        if let Some(receipt) = &self.reduction {
            result["scope_reduction_approval"] = serde_json::json!(receipt.source);
        }
        result
    }

    /// Errors prioritize the attempted citation and recent accepted input,
    /// while authentication and the reviewed revision still use the full set.
    fn reconciliation(&self, input_id: Option<&str>, sha256: Option<&str>) -> String {
        const MAX_REFERENCES: usize = 24;
        const MAX_REFERENCE_BYTES: usize = 4096;
        let recent = self.references.iter().rev();
        let directly_relevant = |reference: &&PlanInputReference| {
            (input_id.is_some() || sha256.is_some())
                && input_id.is_none_or(|id| id == reference.input_id)
                && sha256.is_none_or(|hash| hash == reference.sha256)
        };
        let mut references = Vec::new();
        let mut retained_bytes = 0;
        for reference in recent.clone().filter(directly_relevant)
            .chain(recent.clone().filter(|reference| {
                input_id == Some(reference.input_id.as_str())
                    || sha256 == Some(reference.sha256.as_str())
                    || self.latest.as_deref() == Some(reference.input_id.as_str())
            }))
            .chain(recent)
        {
            if references.contains(&reference) {
                continue;
            }
            let encoded_bytes = serde_json::json!(reference).to_string().len() + 1;
            if retained_bytes + encoded_bytes <= MAX_REFERENCE_BYTES {
                references.push(reference);
                retained_bytes += encoded_bytes;
            }
            if references.len() == MAX_REFERENCES || retained_bytes == MAX_REFERENCE_BYTES {
                break;
            }
        }
        serde_json::json!({
            "scope_change_refs": references,
            "scope_change_reviewed_revision": self.revision,
            "scope_change_ref_occurrences": self.references.len(),
            "scope_change_refs_partial": references.len() < self.references.len(),
        }).to_string()
    }
}

/// An individual error section is capped by serialized bytes. Exact identities
/// are never truncated; the enclosing view gives counts for omitted rows.
#[derive(Serialize)]
struct PlanRepairRows {
    rows: Vec<serde_json::Value>,
    #[serde(skip)]
    remaining: usize,
    omitted: usize,
}

impl Default for PlanRepairRows {
    fn default() -> Self {
        // Rows cost their payload plus a separator; reserve the final bracket.
        Self { rows: Vec::new(), remaining: 4095, omitted: 0 }
    }
}

impl PlanRepairRows {
    fn push_lazy(&mut self, row: impl FnOnce() -> serde_json::Value) {
        if self.rows.len() == 24 {
            self.omitted += 1;
        } else {
            self.push(row());
        }
    }

    fn push(&mut self, row: serde_json::Value) {
        if self.rows.len() < 24
            && let Some(remaining) = self.remaining.checked_sub(row.to_string().len() + 1)
        {
            self.rows.push(row);
            self.remaining = remaining;
        } else {
            self.omitted += 1;
        }
    }
}

impl PlanToolArgs {
    /// Keep the handler's early preflight and the owner's validation identical.
    pub fn validate_full_plan_in_progress(plan: &[PlanStepArg]) -> Result<(), String> {
        let active = || plan.iter().enumerate()
            .filter(|(_, item)| item.status == StepStatus::InProgress);
        if active().take(2).count() < 2 {
            return Ok(());
        }
        let mut repair = PlanRepairRows::default();
        for (index, item) in active() {
            repair.push_lazy(|| serde_json::json!({"index": index, "step_preview": quoted_step(&item.step)}));
        }
        Err(format!(
            "update_plan permits at most one in_progress step at a time; no changes were made. Keep exactly one and mark every other in_progress step completed if finished or pending if unfinished. Check the submitted plan for omitted rows: {}",
            serde_json::json!(repair)
        ))
    }

    fn primary_action_count(&self) -> usize {
        usize::from(self.plan.is_some())
            + usize::from(self.set.is_some())
            + usize::from(!self.pin.is_empty())
            + usize::from(self.inventory.is_some())
    }

    pub fn validate_operation(&self) -> Result<(), String> {
        match self.primary_action_count() {
            1 if self.inventory.is_some() && !self.resolve.is_empty() => {
                Err("inventory reconciliation is separate from checklist resolve; no changes were made".into())
            }
            1 => Ok(()),
            0 if !self.resolve.is_empty() => {
                if self.explanation.is_some() || self.expected_step_revisions.is_some() {
                    return Err("resolve-only cannot edit the explanation or use expected_step_revisions; no changes were made".into());
                }
                Ok(())
            }
            _ => Err("provide exactly one of plan, set, a nonempty pin or inventory, or use resolve with the current expected_revision; no changes were made".into()),
        }
    }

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

/// Canonical lineage already prepared for the matching restored checklist.
#[derive(Debug)]
pub struct RestoredPlanLineage {
    lineage: Arc<PlanLineage>,
    history_head: Option<String>,
    legacy_revision: Option<String>,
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
        Self { lineage, history_head: None, legacy_revision: None }
    }
}

pub struct PlanSnapshotRestoration<'a> {
    response: &'a PlanToolResponse,
    canonical: std::cell::OnceCell<Arc<PlanLineage>>,
    matches_revision: std::cell::OnceCell<bool>,
}

impl PlanToolResponse {
    pub fn restoration(&self) -> PlanSnapshotRestoration<'_> {
        PlanSnapshotRestoration {
            response: self,
            canonical: Default::default(),
            matches_revision: Default::default(),
        }
    }
}

impl PlanSnapshotRestoration<'_> {
    /// A projection can borrow authority only from the same canonical revision.
    pub fn full_lineage_for(
        &self,
        plan: &UpdatePlanArgs,
        revision: Option<&str>,
    ) -> Option<RestoredPlanLineage> {
        let response = self.response;
        if !response.lineage_complete || response.current_plan != *plan
            || revision.is_some_and(|revision| response.revision != revision)
        {
            return None;
        }
        let canonical = self.canonical.get_or_init(|| {
            Arc::new(response.lineage.clone().reconcile_restored(Some(plan)))
        });
        if let Some(revision) = revision {
            let matches = self.matches_revision.get_or_init(|| {
                if legacy_plan_revision_with_lineage(Some(plan), canonical) == revision
                    || legacy_plan_revision_with_lineage(Some(plan), &response.lineage) == revision
                {
                    return true;
                }
                // Only compatibility fallback needs to recreate the historical
                // workflow view. Its metadata participates in authentication but
                // never in the installed state.
                let mut historical = canonical.as_ref().clone();
                historical.workflow.clone_from(&response.lineage.workflow);
                historical.legacy_metadata.clone_from(&response.lineage.legacy_metadata);
                legacy_plan_revision_with_lineage(Some(plan), &historical) == revision
                    || legacy::revision(plan, &response.lineage).as_deref() == Some(revision)
                    || legacy::revision(plan, &historical).as_deref() == Some(revision)
            });
            if !*matches {
                return None;
            }
        }
        let legacy_revision = legacy_plan_revision_with_lineage(Some(plan), canonical);
        let mut lineage = Arc::clone(canonical);
        if response.lineage.legacy_metadata.contains_key("acceptance")
            || response.lineage.legacy_metadata.contains_key("acceptance_history")
        {
            Arc::make_mut(&mut lineage).migrate_legacy_acceptance(&response.lineage.legacy_metadata);
        }
        Some(RestoredPlanLineage {
            lineage,
            history_head: None,
            // Pre-upgrade receipts can still name the restored revision until
            // the restored state changes.
            legacy_revision: Some(legacy_revision),
        })
    }
}

fn complete_lineage() -> bool {
    true
}

const CHECKLIST_COMPLETION_AUTHORITY: &str = "checklist_only";

pub fn checklist_completion_authority() -> String {
    CHECKLIST_COMPLETION_AUTHORITY.to_string()
}

fn plan_revision(plan: Option<&UpdatePlanArgs>) -> String {
    digest_plan_wire(&plan)
}

#[expect(
        clippy::expect_used,
        reason = "plan and lineage use derived JSON-compatible fields and string-keyed maps"
)]
fn digest_plan_wire(value: &impl Serialize) -> String {
    let mut hasher = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), value)
        .expect("plan serializes");
    hex::encode(hasher.finalize())
}

pub fn plan_revision_with_lineage(
    plan: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
) -> String {
    LineageDigest::from_lineage(lineage).revision(plan, !lineage.lineage_gap)
}

fn legacy_plan_revision_with_lineage(
    plan: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
) -> String {
    // Default checklist lineage never contains retained history or versioned
    // identities. Skip rebuilding it when any of those fields rule out equality.
    let could_be_default = lineage.step_identities.is_empty()
        && lineage.workflow.is_empty()
        && lineage.resolved_requirements.is_empty()
        && lineage.step_revisions.is_empty()
        && lineage.accepted_supersessions.is_empty()
        && lineage.legacy_metadata.is_empty()
        && lineage.requirements.values().all(|requirement| requirement.source.is_none()
            && requirement.superseded_reason.is_none() && requirement.inventory.is_none());
    if lineage.is_empty() || (could_be_default && *lineage == PlanLineage::from_plan(plan)) {
        return plan_revision(plan);
    }
    digest_plan_wire(&(plan, lineage))
}

fn plan_step_id(step: &str) -> String {
    hex::encode(Sha256::digest(step.as_bytes()))[..16].to_string()
}

pub fn plan_response_from_tool_output(
    output: &FunctionCallOutputPayload,
) -> Option<(UpdatePlanArgs, Option<String>, Option<RestoredPlanLineage>)> {
    if output.success == Some(false) {
        return None;
    }
    let FunctionCallOutputBody::Text(text) = &output.body else {
        return None;
    };
    let response = serde_json::from_str::<PlanToolResponse>(text).ok()?;
    let revision = (!response.revision.is_empty()).then_some(response.revision.as_str());
    let lineage = response.restoration().full_lineage_for(&response.current_plan, revision);
    let revision = revision.map(str::to_owned);
    Some((response.current_plan, revision, lineage))
}

const PLAN_SNAPSHOT_PREFIX: &str = "<codex_plan_state_v1>\n";
const PLAN_SNAPSHOT_SUFFIX: &str = "\n</codex_plan_state_v1>";
const PLAN_HISTORY_PREFIX: &str = "<codex_plan_state_v2>\n";
const PLAN_HISTORY_SUFFIX: &str = "\n</codex_plan_state_v2>";

fn plan_history_item(json: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!("{PLAN_HISTORY_PREFIX}{json}{PLAN_HISTORY_SUFFIX}"),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn plan_snapshot_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    (role == "developer").then_some(text)
}

pub fn legacy_plan_snapshot_from_item(item: &ResponseItem) -> Option<PlanToolResponse> {
    let json = plan_snapshot_text(item)?
        .strip_prefix(PLAN_SNAPSHOT_PREFIX)?
        .strip_suffix(PLAN_SNAPSHOT_SUFFIX)?;
    serde_json::from_str(json).ok()
}

/// Metadata for locators and fork filtering, not a replay authority. Even an
/// unreadable reserved envelope must not be inherited as a developer message.
#[derive(Default, Deserialize)]
pub struct PlanSnapshotProjection {
    #[serde(default)]
    pub revision: String,
}

pub fn plan_snapshot_from_item(item: &ResponseItem) -> Option<PlanSnapshotProjection> {
    let text = plan_snapshot_text(item)?;
    let (json, suffix) = if let Some(json) = text.strip_prefix(PLAN_HISTORY_PREFIX) {
        (json, PLAN_HISTORY_SUFFIX)
    } else {
        (text.strip_prefix(PLAN_SNAPSHOT_PREFIX)?, PLAN_SNAPSHOT_SUFFIX)
    };
    Some(json.strip_suffix(suffix)
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default())
}

/// A content-based CAS identity shared by the live owner and its projections.
/// Each membership hashes the field, key and value together; XOR lets a
/// transition remove the old leaf and add the new leaf without serializing
/// unchanged rows. Durable ordering is separately bound to the exact bytes
/// of each predecessor record, not to this order-independent fingerprint.
#[derive(Debug, Clone, Copy, Default)]
struct LineageDigest([u8; 32]);

impl LineageDigest {
    #[expect(clippy::expect_used, reason = "lineage leaves contain only JSON-compatible fields")]
    fn toggle(&mut self, field: &str, id: &str, value: &impl Serialize) {
        let mut hasher = Sha256::new();
        serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), &(field, id, value))
            .expect("lineage leaf serializes");
        for (dst, byte) in self.0.iter_mut().zip(hasher.finalize()) {
            *dst ^= byte;
        }
    }

    fn revision(self, plan: Option<&UpdatePlanArgs>, complete: bool) -> String {
        digest_plan_wire(&("codex_plan_revision_v2", plan, self.0, complete))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PlanMapChange<T> {
    Set(T),
    Remove,
}

fn map_changes<T: Clone + Eq + Serialize>(
    field: &str,
    old: &BTreeMap<String, T>,
    new: &BTreeMap<String, T>,
    digest: &mut LineageDigest,
) -> BTreeMap<String, PlanMapChange<T>> {
    let mut changes = BTreeMap::new();
    for (id, old) in old {
        match new.get(id) {
            Some(new) if new == old => {}
            Some(new) => {
                digest.toggle(field, id, old);
                digest.toggle(field, id, new);
                changes.insert(id.clone(), PlanMapChange::Set(new.clone()));
            }
            None => {
                digest.toggle(field, id, old);
                changes.insert(id.clone(), PlanMapChange::Remove);
            }
        }
    }
    for (id, value) in new {
        if !old.contains_key(id) {
            digest.toggle(field, id, value);
            changes.insert(id.clone(), PlanMapChange::Set(value.clone()));
        }
    }
    changes
}

fn apply_map_changes<T: Serialize>(
    field: &str,
    map: &mut BTreeMap<String, T>,
    changes: BTreeMap<String, PlanMapChange<T>>,
    digest: &mut LineageDigest,
) -> bool {
    for (id, change) in changes {
        match change {
            PlanMapChange::Set(value) => {
                digest.toggle(field, &id, &value);
                if let Some(old) = map.insert(id.clone(), value) {
                    digest.toggle(field, &id, &old);
                }
            }
            PlanMapChange::Remove => {
                let Some(old) = map.remove(&id) else {
                    return false;
                };
                digest.toggle(field, &id, &old);
            }
        }
    }
    true
}

// Keep the exact checkpoint and delta domains in sync. The completeness bit
// is separate from lineage rows and cannot be flipped by a delta.
macro_rules! plan_lineage_maps {
    ($($field:ident: $value:ty),+ $(,)?) => {
        #[derive(Default, Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        struct PlanLineageDelta {
            $(
                #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
                $field: BTreeMap<String, PlanMapChange<$value>>,
            )+
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
            resolved_requirements: BTreeMap<String, bool>,
        }

        impl LineageDigest {
            fn from_lineage(lineage: &PlanLineage) -> Self {
                let mut digest = Self::default();
                $(
                    for (id, value) in &lineage.$field {
                        digest.toggle(stringify!($field), id, value);
                    }
                )+
                for id in &lineage.resolved_requirements {
                    digest.toggle("resolved_requirements", id, &());
                }
                digest
            }
        }

        impl PlanLineageDelta {
            fn between(old: &PlanLineage, new: &PlanLineage, digest: &mut LineageDigest) -> Self {
                let mut resolved_requirements = BTreeMap::new();
                for id in old.resolved_requirements.difference(&new.resolved_requirements) {
                    digest.toggle("resolved_requirements", id, &());
                    resolved_requirements.insert(id.clone(), false);
                }
                for id in new.resolved_requirements.difference(&old.resolved_requirements) {
                    digest.toggle("resolved_requirements", id, &());
                    resolved_requirements.insert(id.clone(), true);
                }
                Self {
                    $($field: map_changes(stringify!($field), &old.$field, &new.$field, digest),)+
                    resolved_requirements,
                }
            }

            fn apply(self, lineage: &mut PlanLineage, digest: &mut LineageDigest) -> bool {
                $(
                    if !apply_map_changes(stringify!($field), &mut lineage.$field, self.$field, digest) {
                        return false;
                    }
                )+
                for (id, present) in self.resolved_requirements {
                    digest.toggle("resolved_requirements", &id, &());
                    let changed = if present {
                        lineage.resolved_requirements.insert(id)
                    } else {
                        lineage.resolved_requirements.remove(&id)
                    };
                    if !changed {
                        return false;
                    }
                }
                true
            }
        }
    };
}

plan_lineage_maps! {
    requirements: PlanRequirement,
    step_requirements: Vec<String>,
    step_identities: String,
    workflow: serde_json::Value,
    step_revisions: u64,
    accepted_supersessions: serde_json::Value,
    legacy_metadata: serde_json::Value,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum PlanHistoryBody<C, D> {
    Checkpoint { identity: uuid::Uuid, lineage: C },
    Delta { predecessor: String, changes: D },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlanHistoryRecord<P, R, C, D> {
    current_plan: P,
    revision: R,
    lineage_complete: bool,
    body: PlanHistoryBody<C, D>,
}

#[derive(Default)]
pub struct PlanHistoryReplay {
    saw_record: bool,
    plan: Option<UpdatePlanArgs>,
    validated: Option<ValidatedPlanHistory>,
}

struct ValidatedPlanHistory {
    head: String,
    revision: String,
    lineage: PlanLineage,
    digest: LineageDigest,
}

impl PlanHistoryReplay {
    pub fn is_record(item: &ResponseItem) -> bool {
        plan_snapshot_text(item).is_some_and(|text| text.starts_with(PLAN_HISTORY_PREFIX))
    }

    /// Consume only this owner's surviving records in rollout order. A broken
    /// link invalidates the lineage, not the visible checklist. No older
    /// checkpoint, projection or review record can bridge the missing bytes.
    pub fn observe(&mut self, item: &ResponseItem) {
        let Some(text) = plan_snapshot_text(item)
            .and_then(|text| text.strip_prefix(PLAN_HISTORY_PREFIX))
        else {
            return;
        };
        let had_record = std::mem::replace(&mut self.saw_record, true);
        let previous = self.validated.take();
        type Record = PlanHistoryRecord<UpdatePlanArgs, String, PlanLineage, PlanLineageDelta>;
        let Some((json, record)) = text.strip_suffix(PLAN_HISTORY_SUFFIX)
            .and_then(|json| Some((json, serde_json::from_str::<Record>(json).ok()?)))
        else {
            return;
        };
        let head = hex::encode(Sha256::digest(json.as_bytes()));
        // An identical append can be retried after an uncertain writer acknowledgement.
        if previous.as_ref().is_some_and(|prior| prior.head == head) {
            self.validated = previous;
            return;
        }
        self.plan = Some(record.current_plan);
        let (mut lineage, digest) = match record.body {
            PlanHistoryBody::Checkpoint { identity, lineage }
                if !identity.is_nil() && (!had_record || !record.lineage_complete
                    || previous.as_ref().is_some_and(|prior| prior.revision == record.revision)) =>
            {
                let digest = LineageDigest::from_lineage(&lineage);
                (lineage, digest)
            }
            PlanHistoryBody::Delta { predecessor, changes } => {
                let Some(prior) = previous.filter(|prior| {
                    prior.head == predecessor && (!prior.lineage.lineage_gap) == record.lineage_complete
                }) else {
                    return;
                };
                let ValidatedPlanHistory { mut lineage, mut digest, .. } = prior;
                // Historical requirements can change status, not disappear.
                if changes.requirements.values().any(|change| matches!(change, PlanMapChange::Remove))
                    || !changes.apply(&mut lineage, &mut digest)
                {
                    return;
                }
                (lineage, digest)
            }
            PlanHistoryBody::Checkpoint { .. } => return,
        };
        let Some(plan) = self.plan.as_ref() else {
            return;
        };
        let has_missing_scope = lineage.step_requirements.values().flatten()
            .any(|id| !lineage.requirements.contains_key(id))
            || plan.plan.iter().any(|step| {
                !lineage.step_requirements.get(&lineage.step_id(&step.step)).is_some_and(|ids| {
                    ids.iter().any(|id| lineage.requirements.get(id)
                        .is_some_and(|requirement| requirement.text == step.step))
                })
            });
        if has_missing_scope
            || digest.revision(Some(plan), record.lineage_complete) != record.revision
        {
            return;
        }
        lineage.lineage_gap = !record.lineage_complete;
        self.validated = Some(ValidatedPlanHistory { head, revision: record.revision, lineage, digest });
    }

    /// The ordered event corroborates the checklist but has no lineage of its own.
    pub fn matches_plan_event(&self, plan: &UpdatePlanArgs) -> bool {
        self.plan.as_ref() == Some(plan) && self.validated.is_some()
    }

    pub fn finish(self) -> Option<(Option<UpdatePlanArgs>, RestoredPlanLineage)> {
        if !self.saw_record {
            return None;
        }
        let plan = self.plan;
        let lineage = self.validated.map_or_else(
            || RestoredPlanLineage::with_gap(plan.as_ref(), None),
            |state| RestoredPlanLineage {
                lineage: Arc::new(state.lineage),
                history_head: Some(state.head),
                legacy_revision: None,
            },
        );
        Some((plan, lineage))
    }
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
    changes: PlanLineageDelta,
    checkpoint_identity: Option<uuid::Uuid>,
    record_id: std::sync::OnceLock<String>,
    pub update: PlanStoreUpdate,
}

impl<'a> StagedPlanUpdate<'a> {
    fn new(
        current: tokio::sync::MutexGuard<'a, PlanState>,
        mut next: Option<PlanState>,
        update: PlanStoreUpdate,
    ) -> Self {
        let mut changes = PlanLineageDelta::default();
        if let Some(next) = next.as_mut()
            && !Arc::ptr_eq(&current.lineage, &next.lineage)
        {
            changes = PlanLineageDelta::between(
                &current.lineage, &next.lineage, &mut next.lineage_digest,
            );
        }
        let checkpoint_identity = current.history_head.is_none().then(uuid::Uuid::now_v7);
        Self { current, next, changes, checkpoint_identity, record_id: Default::default(), update }
    }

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
        let old_statuses: HashMap<_, _> = self.current.plan.iter()
            .flat_map(|plan| &plan.plan)
            .map(|step| (self.current.lineage.step_id(&step.step), &step.status))
            .collect();
        // New steps publish their initial status. Removed steps have no
        // current status; structural updates report their removal separately.
        self.update.current.plan.iter().filter_map(|step| {
            let id = self.update.lineage.step_id(&step.step);
            (old_statuses.get(&id).copied() != Some(&step.status))
                .then(|| (id, step.status.clone()))
        }).collect()
    }

    pub fn needs_publication(&self) -> bool {
        match self.update.effect {
            PlanUpdateEffect::AlreadySatisfied => false,
            PlanUpdateEffect::NoOp => !self.current.durably_published,
            _ => true,
        }
    }

    pub fn revision(&self) -> &str {
        self.next.as_ref().unwrap_or(&*self.current).revision()
    }

    #[expect(clippy::expect_used, reason = "staging supplies either a predecessor or a checkpoint identity")]
    pub fn snapshot_item(&self) -> ResponseItem {
        let body = if let Some(predecessor) = &self.current.history_head {
            PlanHistoryBody::Delta { predecessor: predecessor.clone(), changes: &self.changes }
        } else {
            PlanHistoryBody::Checkpoint {
                identity: self.checkpoint_identity.expect("staged checkpoint identity"),
                lineage: self.update.lineage.as_ref(),
            }
        };
        let record = PlanHistoryRecord {
            current_plan: &self.update.current,
            revision: self.revision(),
            lineage_complete: !self.update.lineage.lineage_gap,
            body,
        };
        let json = serde_json::to_string(&record).expect("durable plan record serializes");
        self.record_id.get_or_init(|| hex::encode(Sha256::digest(json.as_bytes())));
        plan_history_item(&json)
    }

    #[expect(clippy::expect_used, reason = "publication can commit only after emitting its staged record")]
    pub fn commit_published(mut self) -> PlanStoreUpdate {
        let head = self.record_id.take().expect("published plan history record");
        let state = self.next.as_mut().unwrap_or(&mut *self.current);
        state.history_head = Some(head);
        state.durably_published = true;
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
    /// Have the owner render the actual original requirements to be retired.
    /// This is a proposal only; publishing the question never changes scope.
    pub async fn scope_reduction_question(
        &self,
        expected_revision: &str,
        target_ids: Vec<String>,
    ) -> Result<RequestUserInputQuestion, String> {
        let current = self.current.lock().await;
        if current.plan.is_none() || current.revision() != expected_revision {
            return Err(format!("scope reduction requires the exact current plan revision {}; no changes were made", current.revision()));
        }
        let count = target_ids.len();
        let selectors: BTreeSet<_> = target_ids.into_iter().collect();
        if selectors.len() != count {
            return Err("scope reduction IDs must be distinct".into());
        }
        let targets = current.lineage.reduction_targets(&selectors)?;
        let mut effect = String::from(
            "These original obligations will be retired without being performed or verified. All other obligations remain unchanged:\n"
        );
        for (id, text) in &targets {
            // Never send only a preview or secure approval for concealed scope.
            // Quote original user/model text so it cannot imitate the two options.
            let text = serde_json::to_string(text).map_err(|error| error.to_string())?;
            if effect.len().saturating_add(id.len()).saturating_add(text.len()).saturating_add(6) > 12_000 {
                return Err("scope reduction is too large to display in full; narrow the proposed reduction; all other work stays open".into());
            }
            effect.push_str(&format!("\n[{id}] {text}"));
        }
        Ok(RequestUserInputQuestion {
            id: scope_reduction_question_id(expected_revision, &selectors, &targets),
            header: "Change scope".into(),
            question: format!("Should these original obligations be removed from the authorized scope?\n\n{effect}"),
            is_other: false,
            is_secret: false,
            options: Some(vec![
                RequestUserInputQuestionOption {
                    label: KEEP_SCOPE_LABEL.into(),
                    description: "Continue under the existing scope; none of the listed obligations are retired.".into(),
                },
                RequestUserInputQuestionOption {
                    label: APPROVE_REDUCTION_LABEL.into(),
                    description: "Retire exactly the listed obligations without counting them as completed.".into(),
                },
            ]),
        })
    }

    pub async fn sampling_revision(&self) -> PlanSamplingRevision {
        let current = self.current.lock().await;
        PlanSamplingRevision {
            state: std::sync::Arc::clone(&current.derived),
            step: std::sync::Arc::new(()),
            checklist: std::sync::Arc::clone(&current.checklist_observation),
        }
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

    /// Durable checklist state, not independent verification or terminal success.
    pub async fn approved_plan_tracker(&self) -> Option<serde_json::Value> {
        #[derive(Default, Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Approval<'a> {
            input_id: &'a str,
            sha256: &'a str,
            completed: usize,
            superseded: usize,
            unresolved: Vec<&'a str>,
        }

        let current = self.current.lock().await;
        let mut approvals = BTreeMap::new();
        for (id, requirement) in current.lineage.requirements.range(APPROVED_PLAN_ID_PREFIX.to_owned()..) {
            if !id.starts_with(APPROVED_PLAN_ID_PREFIX) {
                break;
            }
            let Some(source) = &requirement.source else {
                continue;
            };
            let approval = approvals.entry((&source.input_id, &source.sha256)).or_insert_with(|| Approval {
                input_id: &source.input_id,
                sha256: &source.sha256,
                ..Approval::default()
            });
            if requirement.superseded_reason.is_some()
                && current.lineage.authorized_supersession(id).is_some()
            {
                approval.superseded += 1;
            } else if PlanLineage::requirement_completed(requirement) {
                approval.completed += 1;
            } else {
                approval.unresolved.push(id);
            }
        }
        if approvals.is_empty() {
            return None;
        }
        let incomplete = current.lineage.lineage_gap
            || approvals.values().any(|approval| !approval.unresolved.is_empty());
        Some(serde_json::json!({
            "schemaVersion": 1,
            "authority": "native_checklist_state_not_independent_verification",
            "planRevision": current.revision(),
            "state": if incomplete { "incomplete" } else { "complete" },
            "approvals": approvals.into_values().collect::<Vec<_>>(),
        }))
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
                    let mut from_plan = PlanLineage::from_plan(Some(plan));
                    from_plan.lineage_gap = current.lineage.lineage_gap;
                    fallback = from_plan;
                    &fallback
                } else {
                    current.lineage.as_ref()
                };
                let obligations = lineage.obligation_summary(plan);
                let requirement_texts = obligations.unresolved.iter().filter_map(|id| {
                    if id == PLAN_LINEAGE_GAP_ID {
                        Some((id.clone(), PLAN_LINEAGE_GAP_TEXT.to_owned()))
                    } else {
                        lineage.requirements.get(id).map(|requirement| (id.clone(), requirement.text.clone()))
                    }
                }).collect();
                let progress_revision = digest_plan_wire(&(
                    "codex_plan_progress_v2", &plan.plan, current.lineage_digest.0, !lineage.lineage_gap,
                ));
                Some(PlanExecutionSnapshot {
                    revision: current.revision().to_string(),
                    progress_revision,
                    obligations: Arc::new(obligations),
                    requirement_texts: Arc::new(requirement_texts),
                    original_input_sources: Arc::new(lineage.requirements.iter()
                        .filter_map(|(id, requirement)| {
                            let source = requirement.source.as_ref()?;
                            (id.starts_with(APPROVED_PLAN_ID_PREFIX)
                                || hex::encode(Sha256::digest(requirement.text.as_bytes())) == source.sha256)
                                .then(|| (id.clone(), source.clone()))
                        })
                        .collect()),
                    completed_requirement_ids: Arc::new(lineage.requirements.iter()
                        .filter(|(_, requirement)| PlanLineage::requirement_completed(requirement))
                        .map(|(id, _)| id.clone()).collect()),
                    retired_requirement_ids: Arc::new(lineage.accepted_supersessions.keys()
                        .filter(|id| lineage.authorized_supersession(id).is_some())
                        .cloned().collect()),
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
                    stale_validation_reasons: BTreeMap::new(),
                    changed_validation_dependencies: BTreeSet::new(),
                })
            })
            .clone()
            .map(|mut snapshot| {
                if snapshot.revision != current.revision() {
                    snapshot.revision = current.revision().to_owned();
                }
                snapshot
            })
    }


    pub async fn snapshot_with_lineage(&self) -> Option<(UpdatePlanArgs, PlanLineage)> {
        let current = self.current.lock().await;
        let (plan, lineage) = (current.plan.clone()?, Arc::clone(&current.lineage));
        drop(current);
        Some((plan, lineage.as_ref().clone()))
    }

    /// Select the newest recoverable plan from surviving history, before
    /// rollout-only markers are stripped from that history.
    pub fn reconstruct_from_history(
        items: &[ResponseItem],
        allow_checkpoint: bool,
        is_owned: impl Fn(&ResponseItem) -> bool,
    ) -> Option<(UpdatePlanArgs, RestoredPlanLineage)> {
        let pairs = crate::tool_occurrence::pairs(items);
        let mut reverse = items.iter().enumerate().rev();
        let (plan, revision, lineage) = reverse.find_map(|(index, item)| {
            if let ResponseItem::FunctionCallOutput { output, .. } = item
                && let Some(source) = pairs[index]
                && matches!(&items[source], ResponseItem::FunctionCall {
                    name, namespace: None, ..
                } if name == "update_plan")
            {
                if is_owned(&items[source]) && is_owned(item) {
                    return plan_response_from_tool_output(output);
                }
                return None;
            }
            if !allow_checkpoint {
                return None;
            }
            let snapshot = legacy_plan_snapshot_from_item(item)?;
            let revision = (!snapshot.revision.is_empty()).then_some(snapshot.revision.as_str());
            let lineage = snapshot.restoration().full_lineage_for(&snapshot.current_plan, revision);
            let revision = revision.map(str::to_owned);
            Some((snapshot.current_plan, revision, lineage))
        })?;
        if let Some(lineage) = lineage {
            return Some((plan, lineage));
        }
        // Carry any older recoverable obligations, but only an exact match
        // supplies complete lineage authority for the selected checklist.
        let mut prior = None;
        if allow_checkpoint {
            for (_, item) in reverse {
                let Some(snapshot) = legacy_plan_snapshot_from_item(item) else { continue };
                if let Some(revision) = revision.as_deref()
                    && let Some(exact) = snapshot.restoration().full_lineage_for(&plan, Some(revision))
                {
                    return Some((plan, exact));
                }
                if prior.is_none() && !snapshot.revision.is_empty() {
                    prior = snapshot.restoration().full_lineage_for(&snapshot.current_plan, Some(&snapshot.revision));
                }
            }
        }
        let incomplete = RestoredPlanLineage::with_gap(Some(&plan), prior);
        Some((plan, incomplete))
    }

    /// Identifies the rollout-only envelope independently of JSON validity.
    pub fn is_rollout_snapshot(item: &ResponseItem) -> bool {
        plan_snapshot_text(item).is_some_and(|text| {
            text.starts_with(PLAN_SNAPSHOT_PREFIX) || text.starts_with(PLAN_HISTORY_PREFIX)
        })
    }

    /// Replace checklist, lineage and input authority under the same owner lock.
    /// Missing trustworthy provenance must clear an old in-process register.
    pub async fn restore_reconstructed(
        &self,
        plan: Option<UpdatePlanArgs>,
        lineage: Option<RestoredPlanLineage>,
    ) -> bool {
        let found = plan.is_some();
        let mut current = self.current.lock().await;
        let RestoredPlanLineage { lineage, history_head, legacy_revision } = lineage.unwrap_or_else(|| {
            // A historical plan-only event never claimed to be an original
            // ledger. Preserve its checklist migration path.
            let lineage = Arc::new(PlanLineage::default().reconcile_restored(plan.as_ref()));
            let legacy_revision = plan.as_ref().map(|plan| {
                legacy_plan_revision_with_lineage(Some(plan), &lineage)
            });
            RestoredPlanLineage { lineage, history_head: None, legacy_revision }
        });
        let lineage_digest = LineageDigest::from_lineage(&lineage);
        let legacy_revision = legacy_revision.map(|previous| {
            (previous, lineage_digest.revision(plan.as_ref(), !lineage.lineage_gap))
        });
        *current = PlanState {
            plan,
            lineage,
            durably_published: history_head.is_some(),
            history_head,
            lineage_digest,
            legacy_revision,
            ..Default::default()
        };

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
        let settled = completed_batch.map(|evidence| (InventoryStatus::Verified, evidence));
        self.stage_delegation(turn_id, call_id, inputs, settled, false, false).await
    }

    /// Resolve existing delegation IDs with the same alias precedence as
    /// inventory reconciliation. Used for pre-marker durable rows.
    pub async fn closing_delegation_ids(&self, update: &InventoryUpdate) -> Vec<String> {
        let current = self.current.lock().await;
        let requirements = &current.lineage.requirements;
        update.dispositions.iter().filter(|row| row.status.closes()).filter_map(|row| {
            let key = PlanLineage::existing_inventory_key(requirements, &row.id).ok()?;
            if !requirements.get(&key).is_some_and(|row| row.inventory.is_some()) {
                return None;
            }
            key.strip_prefix(INVENTORY_ID_PREFIX)
                .filter(|id| id.starts_with(DELEGATION_ID_PREFIX)).map(str::to_owned)
        }).collect()
    }

    pub async fn stage_typed_followup_coverage(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        self.stage_delegation(turn_id, call_id, inputs, None, false, true).await
    }

    /// A dispatch that launched no worker, or whose worker the parent withdrew
    /// before it changed anything, delegated nothing. Close the row it opened
    /// so it cannot hold the final answer later.
    pub async fn stage_unlaunched_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let settled = Some((InventoryStatus::NotApplicable, evidence));
        self.stage_delegation(turn_id, call_id, Default::default(), settled, false, false).await
    }

    /// Settle an existing sender row, but never resurrect coverage removed by
    /// a branch change or rollback when late evidence arrives.
    pub async fn stage_delivered_followup(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        self.stage_delegation(
            turn_id, call_id, Default::default(), Some((InventoryStatus::Verified, evidence)), true, true,
        ).await.map(|(_, staged)| staged)
    }

    async fn stage_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        settled: Option<(InventoryStatus, &str)>,
        existing_only: bool,
        native_followup: bool,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let dispatch = serde_json::to_vec(&(turn_id, call_id))?;
        let id = format!("{DELEGATION_ID_PREFIX}{}", hex::encode(Sha256::digest(dispatch)));
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let current = self.current.lock().await;
        if existing_only && !current.lineage.requirements.contains_key(&key) {
            return Ok((id, None));
        }
        // Resolve authentic request-pin identities without detaching lineage.
        // An already retained pin never reopens or replaces the prior row.
        let missing_pins = inputs.initial_pins.into_iter()
            .filter_map(|pin| Some((pin.text, pin.source?)))
            .filter_map(|(text, source)| match PlanLineage::input_id(&text, &source) {
                Ok(pin_id) if current.lineage.requirements.contains_key(&pin_id) => None,
                Ok(pin_id) => Some(Ok((pin_id, text, source))),
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if current.durably_published
            && missing_pins.is_empty()
            && current.lineage.requirements.get(&key).is_some_and(|requirement| {
                (!native_followup || requirement.inventory.as_ref().is_some_and(|row| row.native_followup))
                    && (settled.is_none() || PlanLineage::requirement_completed(requirement)
                        || current.lineage.authorized_supersession(&key).is_some() || requirement.inventory.is_none())
            })
        {
            return Ok((id, None));
        }
        let mut next = current.clone();
        // Creating a plan here must not suppress the first-plan anchor for the
        // user's original scope, including parts not assigned to any worker.
        for (pin_id, text, source) in missing_pins {
            Arc::make_mut(&mut next.lineage).retain_identified_input(pin_id, text, source);
        }
        let retired = next.lineage.authorized_supersession(&key).is_some();
        let requirement = Arc::make_mut(&mut next.lineage).requirements.entry(key).or_insert_with(|| PlanRequirement {
            text: format!(
                "Reconcile delegation from call {call_id:?}: the parent still owns unassigned work and any work left by failed, partial, or canceled attempts."
            ),
            status: StepStatus::Pending,
            source: None,
            superseded_reason: None,
            inventory: Some(InventoryItem { native_followup, ..Default::default() }),
        });
        if native_followup && let Some(item) = requirement.inventory.as_mut() {
            item.native_followup = true;
        }
        // A provisional blocked or unverified disposition still leaves this
        // row open. A final export can settle it without rewriting a closed
        // disposition or an accepted supersession.
        if let Some((status, evidence)) = settled
            && !PlanLineage::requirement_completed(requirement)
            && !retired
            && let Some(item) = requirement.inventory.as_mut()
        {
            requirement.superseded_reason = None;
            requirement.status = StepStatus::Completed;
            item.disposition = Some(InventoryDisposition {
                status,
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
        if current.plan.is_none() {
            // An implicit first plan is visible structure, not an unchanged checklist.
            next.checklist_observation = std::sync::Arc::new(());
            next.sampling_owner = None;
        }
        next.last_closure = None;
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok((id, Some(StagedPlanUpdate::new(current, Some(next), update))))
    }

    /// Add rows at the same commit boundary as the accepted approval message.
    /// Prior rows and lineage remain authoritative, even across approvals.
    pub async fn stage_approved_plan(
        &self,
        input_id: &str,
        exact_input: &str,
        rows: Vec<String>,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        if rows.is_empty() {
            return Ok(None);
        }
        let source = PlanInputReference {
            input_id: input_id.to_owned(),
            sha256: hex::encode(Sha256::digest(exact_input.as_bytes())),
        };
        let current = self.current.lock().await;
        let mut next = current.clone();
        let mut plan = next.plan.take().unwrap_or(UpdatePlanArgs {
            explanation: None,
            plan: Vec::new(),
        });
        let lineage = Arc::make_mut(&mut next.lineage);
        if lineage.requirements.iter().any(|(id, requirement)| {
            id.starts_with(APPROVED_PLAN_ID_PREFIX) && requirement.source.as_ref() == Some(&source)
        }) {
            return Ok(None);
        }
        let mut active = plan.plan.iter().any(|row| row.status == StepStatus::InProgress);
        for (ordinal, text) in rows.into_iter().enumerate() {
            let id = format!("{APPROVED_PLAN_ID_PREFIX}{}", PlanLineage::input_id(
                &format!("{ordinal}:{text}"), &source,
            )?);
            let mut label = text.clone();
            // Keep the exact original obligation, but give repeated display
            // text distinct stable step IDs, including after a prior approval.
            while lineage.step_requirements.contains_key(&lineage.step_id(&label))
                || plan.plan.iter().any(|row| row.step == label)
            {
                label.push_str(&format!(" [approved step {}]", ordinal + 1));
            }
            let status = if std::mem::replace(&mut active, true) {
                StepStatus::Pending
            } else {
                StepStatus::InProgress
            };
            let step_id = lineage.step_id(&label);
            lineage.step_requirements.insert(step_id, vec![id.clone()]);
            lineage.requirements.insert(id, PlanRequirement {
                text: label.clone(),
                status,
                source: Some(source.clone()),
                superseded_reason: None,
                inventory: None,
            });
            plan.plan.push(PlanItemArg { step: label, status });
        }
        next.plan = Some(plan.clone());
        next.derived = Default::default();
        next.sampling_owner = None;
        next.last_closure = None;
        next.checklist_observation = Arc::new(());
        next.delegation_predecessors.clear();
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: if current.plan.is_none() {
                PlanUpdateEffect::Initial
            } else {
                PlanUpdateEffect::StructuralRevision
            },
        };
        Ok(Some(StagedPlanUpdate::new(current, Some(next), update)))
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
                Arc::make_mut(&mut next.lineage).retain_input(pin.text, source)?;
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
        next.checklist_observation = std::sync::Arc::new(());
        // It still only adds input pins: rows, step IDs and step revisions
        // are exactly as the caller read them, and the new pin stays open.
        // Keep the revision the caller holds usable for non-structural
        // updates instead of refusing its next write as stale.
        if current.plan.is_some() {
            let previous = current.revision().to_string();
            if !next.delegation_predecessors.contains(&previous) {
                if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                    next.delegation_predecessors.remove(1);
                }
                next.delegation_predecessors.push(previous);
            }
        } else {
            next.delegation_predecessors.clear();
        }
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok(Some(StagedPlanUpdate::new(current, Some(next), update)))
    }

    /// Prepare an update without publishing the plan or its revision.
    pub async fn stage_tool(&self, mut args: PlanToolArgs) -> Result<StagedPlanUpdate<'_>, String> {
        args.validate_operation()?;
        let resolve_only = args.primary_action_count() == 0;
        let guard = self.current.lock().await;
        // A revision is an opaque 64-hex identity the caller copies by hand.
        // A 16-character exact prefix still names one revision this owner
        // issued; do not refuse a truncated or mistyped tail as stale.
        if args.superseded.is_empty()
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
                        .or_else(|| {
                            let (legacy, migrated) = guard.legacy_revision.as_ref()?;
                            (legacy.starts_with(prefix) && (migrated == current_revision
                                || guard.delegation_predecessors.contains(migrated)))
                                .then_some(migrated.as_str())
                        })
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
            resolve,
            scope_inputs,
            anchor_work_input: _,
        } = args;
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
        // Only host delegation coverage or steering pins separate this
        // revision from the current one. Both add or settle inventory and
        // input pins only, so the checklist the caller read is intact and an
        // update addressing exact rows, inventory IDs or requirement IDs is
        // not stale: every hidden addition stays open. Structural
        // replacements keep the strict fence.
        let delegation_only_since_expected = plan.is_none()
            && expected_revision.as_ref().is_some_and(|expected| {
                guard.delegation_predecessors.contains(expected)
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
                "resolve-only requires the exact current expected_revision"
            } else if missing_resolve_revision {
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
            return Ok(StagedPlanUpdate::new(guard, None, update));
        }
        let mut current = guard.clone();
        let mut lineage = std::mem::take(&mut current.lineage);
        // Anchor a checklist to the authentic request, not to its summary.
        // A replacement can start new work after a plan persisted across turns.
        // Retirement still requires the existing scope-authorization path.
        if anchor_input && let Some(inputs) = &scope_inputs {
            for pinned in &inputs.initial_pins {
                if let Some(source) = &pinned.source {
                    Arc::make_mut(&mut lineage).retain_input(pinned.text.clone(), source.clone())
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
                let source = source.as_ref().filter(|reference| inputs.permits(
                    reference, scope_change_reviewed_revision.as_deref(),
                )).ok_or_else(|| format!(
                    "pin source must cite authentic accepted user text, reconciled with later input; no changes were made. Available input provenance: {}",
                    inputs.reconciliation(
                        source.as_ref().map(|reference| reference.input_id.as_str()),
                        source.as_ref().map(|reference| reference.sha256.as_str()),
                    )
                ))?;
                Arc::make_mut(&mut lineage).retain_input(pinned.text, source.clone())
                    .map_err(|error| format!("could not identify pinned requirement: {error}"))?;
            }
        }
        let inventory_changed = if let Some(inventory) = inventory {
            Arc::make_mut(&mut lineage).reconcile_inventory(inventory, &validated_receipts, &verified_worker_proofs)?;
            lineage != guard.lineage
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
            PlanToolArgs::validate_full_plan_in_progress(&plan)?;
            let structural = current.plan.as_ref().is_none_or(|previous| {
                previous.plan.len() != plan.len()
                    || previous.plan.iter().zip(&plan).any(|(old, new)| old.step != new.step)
            }) || plan.iter().any(|step| !step.continues.is_empty()) || !superseded.is_empty();
            if structural {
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
                            requirement.superseded_reason = Some("User approved retirement of this exact obligation via request_user_input".into());
                        }
                        lineage.resolved_requirements.remove(&id);
                        lineage.accepted_supersessions.insert(id, receipt.clone());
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
                if lineage.requirements.get(&id).is_some_and(|r| r.inventory.is_some()) {
                    return Err(format!("inventory ID {id:?} requires an explicit disposition; no changes were made"));
                }
                let pinned = !id.starts_with(APPROVED_PLAN_ID_PREFIX)
                    && lineage.requirements.get(&id).is_some_and(|r| r.source.is_some());
                if !lineage.requirements.contains_key(&id)
                    || !descendants_completed.get(id.as_str()).copied().unwrap_or(pinned)
                {
                    return Err(format!("resolve requires a known pinned requirement or original requirement with descendants, and all descendant steps completed: {id}; no changes were made"));
                }
                lineage.resolved_requirements.insert(id.clone());
                if let Some(requirement) = lineage.requirements.get_mut(&id) {
                    requirement.status = StepStatus::Completed;
                    requirement.superseded_reason = None;
                }
            }
        }
        if let Some(previous) = &current.plan {
            let previous_steps = previous
                .plan
                .iter()
                .map(|step| (guard.lineage.step_id(&step.step), step))
                .collect::<HashMap<_, _>>();
            for step in &next.plan {
                let id = lineage.step_id(&step.step);
                if previous_steps.get(&id).is_some_and(|old| {
                    *old != step
                        || guard.lineage.step_requirements.get(&id)
                            != lineage.step_requirements.get(&id)
                }) {
                    let version = guard
                        .lineage
                        .step_revisions
                        .get(&id)
                        .copied()
                        .unwrap_or_default();
                    Arc::make_mut(&mut lineage).step_revisions.insert(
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
        if (lineage_changed && update.effect.is_no_progress())
            || (inventory_changed && update.effect == PlanUpdateEffect::StatusOnly)
        {
            update.effect = PlanUpdateEffect::StructuralRevision;
        }
        if !std::sync::Arc::ptr_eq(&current.derived, &guard.derived) {
            // Earlier revisions no longer describe this checklist.
            current.delegation_predecessors.clear();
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

    fn conflict_view(
        state: &PlanState,
        revision: &str,
        replacement: Option<&[PlanStepArg]>,
        statuses: Option<&[PlanStatusUpdate]>,
        inventory: Option<&InventoryUpdate>,
        resolve: &[String],
        superseded: &[SupersededStep],
    ) -> serde_json::Value {
        let requested_steps = replacement.into_iter().flatten()
            .flat_map(|row| row.continues.iter().map(String::as_str))
            .chain(superseded.iter().map(|row| row.step_id.as_str()))
            .collect::<HashSet<_>>();
        let resolved = resolve.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let statuses = statuses.unwrap_or_default();
        let requested_indices = statuses.iter().filter_map(|row| row.index).collect::<HashSet<_>>();
        let requested_ids = statuses.iter().filter_map(|row| row.step_id.as_deref())
            .collect::<HashSet<_>>();
        let activates = statuses.iter().any(|row| row.status == StepStatus::InProgress);
        let mut steps = PlanRepairRows::default();
        let mut other_steps = PlanRepairRows::default();
        let mut represented = HashSet::new();
        for (index, row) in state.plan.iter().flat_map(|plan| &plan.plan).enumerate() {
            let id = state.lineage.step_id(&row.step);
            for requirement_id in state.lineage.step_requirements.get(&id).into_iter().flatten() {
                if state.lineage.requirements.get(requirement_id)
                    .is_some_and(|requirement| requirement.text == row.step)
                {
                    represented.insert(requirement_id.as_str());
                }
            }
            let is_requested = requested_steps.contains(id.as_str())
                || requested_indices.contains(&index)
                || requested_ids.contains(id.as_str())
                || id.char_indices().map(|(len, _)| len).filter(|len| *len >= 8)
                    .any(|len| requested_ids.contains(&id[..len]))
                || (!resolved.is_empty() && state.lineage.step_requirements.get(&id).is_some_and(
                    |ids| ids.iter().any(|id| resolved.contains(id.as_str())),
                ))
                || (activates && row.status == StepStatus::InProgress);
            if is_requested || replacement.is_some() {
                let version = state.lineage.step_revision(&id);
                let mut view = serde_json::json!({
                    "index": index, "step_id": id, "step_revision": version, "status": row.status,
                });
                if row.step.len() <= 160 {
                    view["step"] = serde_json::json!(row.step);
                } else {
                    view["step_preview"] = serde_json::json!(quoted_step(&row.step));
                }
                if is_requested {
                    steps.push(view);
                } else {
                    other_steps.push(view);
                }
            } else {
                other_steps.omitted += 1;
            }
        }
        let mut obligations = PlanRepairRows::default();
        let mut requested = resolved;
        requested.extend(superseded.iter().map(|row| row.step_id.as_str()));
        for id in &requested {
            if let Some(row) = state.lineage.requirements.get(*id) {
                obligations.push(serde_json::json!({
                    "id": id, "status": row.status, "source": row.source,
                    "superseded": state.lineage.authorized_supersession(id).is_some(),
                }));
            }
        }
        if let Some(inventory) = inventory {
            let mut seen = HashSet::new();
            let declarations = inventory.required.iter()
                .filter(|row| row.id.len() <= 128)
                .map(|row| (row.id.as_str(), format!("{INVENTORY_ID_PREFIX}{}", row.id)));
            let dispositions = inventory.dispositions.iter().filter_map(|row| {
                PlanLineage::existing_inventory_key(&state.lineage.requirements, &row.id)
                    .ok().map(|key| (row.id.as_str(), key))
            });
            for (id, key) in declarations.chain(dispositions) {
                if let Some(row) = state.lineage.requirements.get(&key)
                    && let Some(item) = &row.inventory
                    && seen.insert(key.clone())
                {
                    let disposition = item.disposition.as_ref();
                    obligations.push(serde_json::json!({
                        "inventory_id": id, "active": state.lineage.authorized_supersession(&key).is_none(), "status": row.status,
                        "disposition_status": disposition.map(|value| value.status),
                    }));
                }
            }
        }
        let summary = state.plan.as_ref().map(|plan| state.lineage.obligation_summary(plan))
            .unwrap_or_default();
        let mut carried = PlanRepairRows::default();
        for id in &summary.unresolved {
            let Some(requirement) = state.lineage.requirements.get(id)
                .filter(|row| row.source.is_none() && row.inventory.is_none()
                    && !represented.contains(id.as_str()))
            else {
                continue;
            };
            let mut row = serde_json::json!({"id": id, "status": requirement.status});
            if requirement.text.len() <= 160 {
                row["requirement"] = serde_json::json!(requirement.text);
            } else {
                row["requirement_preview"] = serde_json::json!(quoted_step(&requirement.text));
            }
            carried.push(row);
        }
        let mut other_open = PlanRepairRows::default();
        if replacement.is_some() {
            for id in summary.unresolved.iter().filter(|id| !requested.contains(id.as_str())) {
                other_open.push(serde_json::json!(id));
            }
        }
        serde_json::json!({
            "revision": revision, "steps": steps.rows, "other_steps": other_steps.rows,
            "repair_steps_omitted": steps.omitted, "other_steps_omitted": other_steps.omitted,
            "obligations": {
                "unresolved_count": summary.unresolved.len(),
                "completed": summary.completed, "superseded": summary.superseded,
                "requested": obligations.rows, "requested_omitted": obligations.omitted,
                "carried": carried.rows, "carried_omitted": carried.omitted,
                "other_open_ids": other_open.rows, "other_open_omitted": other_open.omitted,
            },
            "completion_authority": checklist_completion_authority(),
        })
    }

    fn authorize_scope_changes(
        lineage: &PlanLineage,
        revision: &str,
        superseded: &[SupersededStep],
        instructions: &BTreeMap<String, String>,
        references: &BTreeMap<String, PlanInputReference>,
        inputs: Option<&PlanScopeInputs>,
    ) -> Result<Option<(ScopeReductionReceipt, BTreeMap<String, String>)>, String> {
        if superseded.is_empty() && instructions.is_empty() && references.is_empty() {
            return Ok(None);
        }
        if !instructions.is_empty() {
            return Err("free-form instructions cannot reduce scope; use explicit request_user_input scope_reduction approval; no changes were made".into());
        }
        let refusal = || String::from(
            "scope retirement requires the latest explicit user choice approving the exact current revision and target IDs through request_user_input scope_reduction; no changes were made"
        );
        let selectors: BTreeSet<_> = superseded.iter().map(|entry| entry.step_id.clone()).collect();
        let targets = lineage.reduction_targets(&selectors)?;
        let Some(receipt) = inputs.and_then(|inputs| inputs.reduction.as_ref()) else {
            return Err(refusal());
        };
        if receipt.question_id != scope_reduction_question_id(revision, &selectors, &targets)
            || references.len() != selectors.len()
            || !selectors.iter().all(|id| references.get(id) == Some(&receipt.source))
        {
            return Err(refusal());
        }
        Ok(Some((receipt.clone(), targets)))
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
        let current = current.as_ref().ok_or("create a plan before updating statuses")?;
        let mut next = current.clone();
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
        // A single ID lookup is already one scan. In a batch, resolve and sort
        // identities once so every exact or abbreviated lookup reuses them.
        let step_index = (updates.iter().filter(|update| update.step_id.is_some()).take(2).count() == 2)
            .then(|| {
                let mut steps = next.plan.iter().enumerate()
                    .map(|(index, step)| (lineage.step_id(&step.step), index))
                    .collect::<Vec<_>>();
                steps.sort_unstable();
                steps
            });
        for update in updates {
            by_step_id |= update.step_id.is_some();
            let index = match (update.index, update.step_id.as_deref()) {
                (Some(index), None) => index,
                (None, Some(id)) => {
                    let matches_id = |current_id: &str| {
                        current_id == id || (id.len() >= 8 && current_id.starts_with(id))
                    };
                    let matches = if let Some(steps) = &step_index {
                        let start = steps.partition_point(|(current_id, _)| current_id.as_str() < id);
                        steps[start..].iter()
                            .take_while(|(current_id, _)| matches_id(current_id))
                            .map(|(_, index)| *index)
                            .take(2).collect::<Vec<_>>()
                    } else {
                        next.plan.iter().enumerate()
                            .filter(|(_, item)| matches_id(&lineage.step_id(&item.step)))
                            .map(|(index, _)| index)
                            .take(2).collect()
                    };
                    if matches.len() != 1 {
                        let mut repair = PlanRepairRows::default();
                        for (index, item) in next.plan.iter().enumerate() {
                            let current_id = lineage.step_id(&item.step);
                            if matches.is_empty() || matches_id(&current_id) {
                                repair.push_lazy(|| serde_json::json!({
                                    "index": index, "step_revision": lineage.step_revision(&current_id),
                                    "step_id": current_id, "step_preview": quoted_step(&item.step),
                                    "status": current.plan[index].status,
                                }));
                            }
                        }
                        return Err(format!(
                            "unknown, too short, or ambiguous plan step ID {}; use a full ID or a unique prefix of at least 8 characters. No changes were made. Current repair rows at revision {revision} (consult the latest full_v1 plan receipt for omitted rows): {}",
                            quoted_step(id), serde_json::json!(repair)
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
            let version = lineage.step_revision(&id);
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
        if next.plan.iter().filter(|item| item.status == StepStatus::InProgress).take(2).count() > 1 {
            // Never infer that the earlier step finished: completion is the
            // caller's claim. Name the conflict and how to repair it instead.
            return Err(in_progress_conflict(&next, lineage, &activated, by_step_id, revision));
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
            Some(previous) if previous.plan == next.plan => PlanUpdateEffect::ExplanationOnly,
            Some(previous) if same_structure(previous, &next) => PlanUpdateEffect::StatusOnly,
            Some(_) => PlanUpdateEffect::StructuralRevision,
        };
        if !effect.is_no_progress() {
            Arc::make_mut(&mut current.lineage).update_statuses(&next);
        }
        if effect != PlanUpdateEffect::NoOp {
            current.durably_published = false;
            current.derived = if effect == PlanUpdateEffect::ExplanationOnly {
                std::sync::Arc::new(PlanDerived {
                    revision: Default::default(),
                    execution: std::sync::Arc::clone(&current.derived.execution),
                })
            } else {
                Default::default()
            };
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
    mapped: &HashSet<&str>,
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
            if !previous_by_id.contains_key(id.as_str()) && lineage.orphan(id, mapped).is_none() {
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
        if let Some(orphan) = lineage.orphan(&entry.step_id, mapped) {
            let reason = entry.reason.trim();
            if reason.is_empty()
                || !dropped.insert(entry.step_id.as_str())
                || continued.contains(entry.step_id.as_str())
            {
                return Err("an orphan must be continued or superseded with one non-empty reason, not both; no changes were made".into());
            }
            records.push(format!(
                "Scope retirement proposal {}: {reason}",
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
            "Scope retirement proposal {}: {reason}",
            quoted_step(&original.step)
        ));
    }
    let mut unaccounted = PlanRepairRows::default();
    for (id, item) in previous_steps.iter().filter(|(id, item)| {
        item.status != StepStatus::Completed
            && !retained.contains(item.step.as_str())
            && !continued.contains(id.as_str())
            && !dropped.contains(id.as_str())
    }) {
        unaccounted.push_lazy(|| serde_json::json!({"step_id": id, "step_preview": quoted_step(&item.step), "status": item.status}));
    }
    if !unaccounted.rows.is_empty() || unaccounted.omitted != 0 {
        return Err(format!(
            "every unfinished step a plan revision removes must be carried forward or superseded; no changes were made. Add each ID to `continues` on the step that carries its obligations, or list it in `superseded` with the user-authorized reason. Compare with the latest full_v1 plan receipt for omitted rows: {}",
            serde_json::json!(unaccounted)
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
fn in_progress_conflict(
    plan: &UpdatePlanArgs,
    lineage: &PlanLineage,
    activated: &HashSet<usize>,
    by_step_id: bool,
    revision: &str,
) -> String {
    let active = || plan.plan.iter().enumerate()
        .filter(|(_, item)| item.status == StepStatus::InProgress);
    let keep = active().find(|(index, _)| activated.contains(index))
        .or_else(|| active().next());
    let mut repair = PlanRepairRows::default();
    let mut push = |index: usize, item: &PlanItemArg, status: &str| repair.push_lazy(|| {
        let id = lineage.step_id(&item.step);
        let address = if by_step_id {
            serde_json::json!({"step_id": id, "status": status})
        } else {
            serde_json::json!({"index": index, "status": status})
        };
        serde_json::json!({
            "index": index, "step_revision": lineage.step_revision(&id), "step_id": id,
            "step_preview": quoted_step(&item.step), "set_by_this_call": activated.contains(&index),
            "suggested_update": address,
        })
    });
    // Show the proposed kept row and the previously active rows first.
    if let Some((index, item)) = keep {
        push(index, item, "in_progress");
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && !activated.contains(index))
    {
        push(index, item, "pending");
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && activated.contains(index))
    {
        push(index, item, "pending");
    }
    format!(
        "update_plan permits at most one in_progress step at a time; no changes were made. In the corrected call, mark each other step completed only if finished or pending to pause it. Consult the latest full_v1 plan receipt and the submitted set for omitted rows. Repair rows at revision {revision}: {}",
        serde_json::json!(repair)
    )
}

#[cfg(test)]
mod inventory_conflict_tests {
    use super::*;

    #[test]
    fn contract_audit_conflict_view_resolves_disposition_ids_without_reinterpreting_declarations() -> serde_json::Result<()> {
        let mut state = PlanState::default();
        for (id, status) in [
            ("inventory:build", StepStatus::Pending),
            ("inventory:inventory:build", StepStatus::Completed),
        ] {
            Arc::make_mut(&mut state.lineage).requirements.insert(
                id.to_string(),
                PlanRequirement {
                    text: id.to_string(),
                    status,
                    source: None,
                    superseded_reason: None,
                    inventory: Some(InventoryItem::default()),
                },
            );
        }
        let disposition = serde_json::json!({
            "id": "inventory:build", "status": "unverified", "evidence": "test"
        });
        for (required, expected) in [
            (serde_json::json!([]), serde_json::json!(["pending"])),
            (
                serde_json::json!([{"id": "inventory:build", "requirement": "test"}]),
                serde_json::json!(["completed", "pending"]),
            ),
        ] {
            let inventory = serde_json::from_value(serde_json::json!({
                "required": required, "dispositions": [disposition.clone()]
            }))?;
            let view = PlanStore::conflict_view(&state, "current", None, None, Some(&inventory), &[], &[]);
            let statuses: Vec<_> = view["obligations"]["requested"]
                .as_array().expect("requested obligation rows")
                .iter().map(|row| &row["status"]).collect();
            assert_eq!(serde_json::json!(statuses), expected);
        }
        Ok(())
    }
}
