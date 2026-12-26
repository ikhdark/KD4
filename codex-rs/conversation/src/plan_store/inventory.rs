//! Inventory rows: identity, retained binding and disposition admission.

mod views;

pub(in crate::plan_store) use views::agent_task_get;

use super::DELEGATION_ID_PREFIX;
use super::InventoryStatus;
use super::PlanLineage;
use super::PlanRequirement;
use super::PlanValidationEvidence;
use super::PlanValidationReceipt;
use codex_agent_task_store::PlanWorkerProofTarget;
use codex_agent_task_store::VerifiedPlanWorkerProof;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::validation::NativeValidation;
use codex_protocol::validation::ValidationTerminalStatus;
use std::collections::BTreeMap;
use std::collections::HashSet;
use codex_agent_task_store::AssignmentId;
use serde::Deserialize;
use serde::Serialize;
use super::coverage::PlanSpawnBinding;
use super::inventory;

const INVENTORY_NATIVE_ARGV_REPLAY: &str =
    "validation_argv is only for replaying an existing supported native check binding, not for behavioral verification";

// The plan ledger predates the distinct check result. Keep its durable
// spelling (and therefore previous checkpoint digests), but expose the
// command's own terminal status at the tool boundary.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub(super) enum DispositionStatus {
    Claim(InventoryStatus),
    Check(ValidationTerminalStatus),
}

impl DispositionStatus {
    pub(super) fn closes(self) -> bool {
        match self {
            Self::Claim(status) => status.closes(),
            Self::Check(status) => status.is_success(),
        }
    }

    fn for_item(self, item: &InventoryItem) -> Option<InventoryStatus> {
        match self {
            // Legacy verified + validation_receipt_id still goes through the
            // same exact native check below; it cannot verify another row.
            Self::Claim(status) => Some(status),
            Self::Check(ValidationTerminalStatus::Succeeded) if item.validation_argv.is_some() => {
                Some(InventoryStatus::Verified)
            }
            Self::Check(_) => None,
        }
    }
}

enum RetainedBinding<'a> {
    Unbound,
    Check { argv: &'a [String], artifact_id: &'a str },
    Source(&'a VerifiedPlanWorkerProof),
    Invalid,
}

impl InventoryItem {
    // Classify once for display and settlement. A legacy or malformed closing
    // status must not bypass live revalidation, even if it says no_defect.
    fn retained_binding<'a>(&'a self, claim: &'a InventoryDisposition) -> RetainedBinding<'a> {
        match (
            self.validation_argv.as_deref(), &self.worker_evidence,
            claim.validation_receipt_id.as_deref(), &claim.worker_proof, claim.status,
        ) {
            (None, None, None, None, _) => RetainedBinding::Unbound,
            (Some(argv), None, Some(artifact_id), None, InventoryStatus::Verified) =>
                RetainedBinding::Check { argv, artifact_id },
            (None, Some(policy), None, Some(proof), InventoryStatus::Verified) if policy.matches(proof) =>
                RetainedBinding::Source(proof),
            _ => RetainedBinding::Invalid,
        }
    }

}

impl WorkerEvidenceRequirement {
    fn matches(&self, proof: &VerifiedPlanWorkerProof) -> bool {
        self.assignment_id == proof.target.assignment_id
            && self.criterion_id == proof.target.criterion_id
            && self.requirement == proof.requirement
            && codex_agent_task_store::is_inspection_requirement(&self.requirement)
    }
}

impl PlanRequirement {
    /// Apply an admitted disposition without changing its evidence or owner.
    /// The caller has already excluded authorized retirements.
    pub(super) fn record_inventory_disposition(
        &mut self,
        disposition: InventoryDisposition,
        parent_delegation_report: bool,
    ) {
        if let Some(item) = &mut self.inventory {
            self.superseded_reason = None;
            self.status = if disposition.status.closes() {
                StepStatus::Completed
            } else {
                StepStatus::Pending
            };
            item.disposition = Some(disposition);
            item.parent_delegation_report = parent_delegation_report;
        }
    }
}

impl InventoryUpdate {
    pub fn has_worker_evidence(&self) -> bool {
        self.worker_requirements().next().is_some() || self.worker_proofs().next().is_some()
    }

    pub fn worker_requirements(&self) -> impl Iterator<Item = (super::AssignmentId, &str, &str)> {
        self.required.iter().filter_map(|row| {
            let policy = row.worker_evidence.as_ref()?;
            Some((policy.assignment_id, policy.criterion_id.as_str(), policy.requirement.as_str()))
        })
    }

    pub fn worker_proofs(&self) -> impl Iterator<Item = &PlanWorkerProofTarget> {
        self.dispositions.iter().filter_map(|row| row.worker_proof.as_ref())
    }

    pub fn validation_receipts(&self) -> impl Iterator<Item = &str> {
        self.dispositions.iter().filter_map(|update| update.validation_receipt_id.as_deref())
    }
}

impl PlanLineage {
    pub fn native_followup_refusal(id: &str) -> String {
        format!("inventory ID {id:?}: exact native follow-up settlement is owner-managed; no changes were made")
    }

    /// Delegation rows settle through their own receipts, never through `resolve`.
    pub fn is_delegation_row(&self, id: &str) -> bool {
        let row = id.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(id);
        row.starts_with(DELEGATION_ID_PREFIX)
            && self.requirements.get(&format!("{INVENTORY_ID_PREFIX}{row}")).is_some_and(|r| r.inventory.is_some())
    }

    pub fn delegation_ids(unresolved: &[String]) -> Vec<&str> {
        unresolved.iter().filter_map(|id| id.strip_prefix(INVENTORY_ID_PREFIX))
            .filter(|id| id.starts_with(DELEGATION_ID_PREFIX)).collect()
    }

    pub(super) fn completed_validation_receipts(&self) -> impl Iterator<Item = PlanValidationReceipt> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            let item = requirement.inventory.as_ref()?;
            let disposition = item.disposition.as_ref()?;
            if !Self::requirement_completed(requirement) {
                return None;
            }
            let evidence = match item.retained_binding(disposition) {
                RetainedBinding::Unbound => return None,
                RetainedBinding::Check { argv, artifact_id } => PlanValidationEvidence::Command {
                    argv: argv.to_vec(), artifact_id: artifact_id.to_owned(),
                },
                RetainedBinding::Source(proof) => PlanValidationEvidence::Worker(Box::new(proof.clone())),
                RetainedBinding::Invalid => PlanValidationEvidence::InvalidBinding,
            };
            Some(PlanValidationReceipt {
                obligation_id: id.clone(), requirement: requirement.text.clone(), evidence,
            })
        })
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
        Self::qualified_inventory_entry(
            &self.requirements, &format!("{INVENTORY_ID_PREFIX}{external_id}"),
        )
    }

    fn inventory_external_id(id: &str) -> &str {
        // Inventory iterators and lookups only return keys with this prefix.
        &id[INVENTORY_ID_PREFIX.len()..]
    }

    // A qualified name wins only if it denotes an actual inventory row.
    // Otherwise the request used the prefix as part of its external ID.
    fn qualified_inventory_entry<'a>(
        requirements: &'a BTreeMap<String, PlanRequirement>,
        id: &str,
    ) -> Option<(&'a str, &'a PlanRequirement, &'a InventoryItem)> {
        if !id.starts_with(INVENTORY_ID_PREFIX) {
            return None;
        }
        let (id, row) = requirements.get_key_value(id)?;
        Some((id.as_str(), row, row.inventory.as_ref()?))
    }

    pub(super) fn existing_inventory_key(requirements: &BTreeMap<String, PlanRequirement>, id: &str) -> Result<String, String> {
        let external = Self::qualified_inventory_entry(requirements, id)
            .map_or(id, |(key, _, _)| Self::inventory_external_id(key));
        Self::inventory_key(external)
    }

    fn inventory_key(external: &str) -> Result<String, String> {
        if external.is_empty() || external.len() > 128
            || external.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
        {
            return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
        }
        Ok(format!("{INVENTORY_ID_PREFIX}{external}"))
    }

    pub(super) fn reconcile_inventory(
        &mut self, update: InventoryUpdate,
        validated_receipts: &BTreeMap<String, Result<Vec<String>, String>>,
        verified_worker_proofs: &[VerifiedPlanWorkerProof],
    ) -> Result<(), String> {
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
            let key = Self::inventory_key(&id)?;
            if id.starts_with(INVENTORY_ID_PREFIX) && !self.requirements.contains_key(&key) {
                return Err("external inventory IDs must not use the reserved inventory: prefix; no changes were made".into());
            }
            if !valid_text(&requirement) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid requirement for {id:?}; no changes were made"));
            }
            let native_validation = match validation_argv.as_deref() {
                Some(argv) => Some(NativeValidation::parse(argv).ok_or_else(|| {
                    format!("inventory ID {id:?}: {INVENTORY_NATIVE_ARGV_REPLAY}. {} No changes were made.", codex_protocol::validation::NATIVE_VALIDATION_HELP)
                })?),
                None => None,
            };
            if let Some(worker) = &worker_evidence
                && (validation_argv.is_some() || !valid_text(&worker.criterion_id)
                    || !valid_text(&worker.requirement)
                    || !codex_agent_task_store::is_inspection_requirement(&worker.requirement))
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
            if let Some(command) = native_validation {
                command.require_fresh_evidence().map_err(|reason| {
                    format!("inventory ID {id:?}: {reason} No changes were made.")
                })?;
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
            let Some(item) = requirement.inventory.as_ref().filter(|_| !retired) else {
                return Err(format!("inventory ID {id:?} is not active; no changes were made"));
            };
            let status = status.for_item(item).ok_or_else(|| {
                format!("inventory ID {id:?}: succeeded is only for a validation_argv check; no changes were made")
            })?;
            if item.native_followup && (status.closes() || requirement.status == StepStatus::Completed) {
                return Err(Self::native_followup_refusal(&id));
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
                (Some(_), status, _) if status.closes() =>
                    return Err(format!("inventory ID {id:?} requires a previously declared, independently checked worker proof to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite worker proof for this criterion or disposition; no changes were made")),
                _ => None,
            };
            match (&item.validation_argv, status, &validation_receipt_id) {
                (Some(expected), InventoryStatus::Verified, Some(call_id)) => {
                    let actual = validated_receipts.get(call_id)
                        .ok_or_else(|| format!("inventory ID {id:?} needs a successful native validation receipt owned by this thread; no changes were made"))?
                        .as_ref().map_err(|reason| format!("inventory ID {id:?}, validation_receipt_id {call_id:?}: {reason}; no changes were made"))?;
                    if actual != expected {
                        return Err(format!("inventory ID {id:?}: retained receipt workload does not match the criterion; no changes were made"));
                    }
                }
                (Some(_), status, _) if status.closes() =>
                    return Err(format!("inventory ID {id:?} requires succeeded with a matched native check receipt to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite a validation receipt for this criterion or disposition; no changes were made")),
                _ => {}
            }
            let parent_delegation_report = !item.native_followup
                && key.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|id| id.starts_with(DELEGATION_ID_PREFIX));
            requirement.record_inventory_disposition(InventoryDisposition {
                status, evidence, validation_receipt_id, worker_proof,
            }, parent_delegation_report);
        }
        Ok(())
    }
}

pub(super) use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerEvidenceRequirement {
    assignment_id: AssignmentId,
    criterion_id: String,
    requirement: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InventoryItem {
    // The typed follow-up owner, not model-supplied inventory evidence,
    // settles this row. Persist before accepting the mailbox side effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) native_followup: bool,
    /// Set only by the dispatch owner, never by an inventory disposition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) unlaunched: bool,
    /// Distinguish a parent's reconciliation from native delivery without
    /// reclassifying legacy records that did not retain this distinction.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) parent_delegation_report: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) spawn: Option<PlanSpawnBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) disposition: Option<InventoryDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) validation_argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_evidence: Option<WorkerEvidenceRequirement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryDisposition {
    pub(super) status: InventoryStatus,
    pub(super) evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) validation_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_proof: Option<VerifiedPlanWorkerProof>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryUpdate {
    #[serde(default)]
    pub(super) required: Vec<InventoryEntry>,
    #[serde(default)]
    pub(super) dispositions: Vec<InventoryDispositionUpdate>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryEntry {
    pub(super) id: String,
    requirement: String,
    validation_argv: Option<Vec<String>>,
    worker_evidence: Option<WorkerEvidenceRequirement>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryDispositionUpdate {
    pub(super) id: String,
    pub(super) status: inventory::DispositionStatus,
    evidence: String,
    validation_receipt_id: Option<String>,
    worker_proof: Option<PlanWorkerProofTarget>,
}
