//! Owns how inventory rows are shown to the model.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_agent_task_store::FollowupStatus;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::pending::Kind;
use codex_protocol::plan_tool::pending::NextOperation;
use codex_protocol::plan_tool::pending::Owner;
use codex_protocol::validation::ValidationTerminalStatus;
use codex_verification::assurance::EvidenceScope;

use super::INVENTORY_ID_PREFIX;
use super::InventoryDisposition;
use super::InventoryItem;
use super::RetainedBinding;
use super::super::APPROVED_PLAN_ID_PREFIX;
use super::super::DELEGATION_ID_PREFIX;
use super::super::InventoryStatus;
use super::super::PLAN_LINEAGE_GAP_TEXT;
use super::super::PlanLineage;
use super::super::PlanRequirement;
use super::super::mapped_requirement_ids;

const FOLLOWUP_CANNOT_SETTLE: &str =
    "Original follow-up cannot settle by waiting. Report the open dispatch and reconcile remaining work separately; successor work cannot certify this attempt.";
const FOLLOWUP_NEEDS_GATE_REVIEW: &str =
    "Inspect the exact completed attempt and decide the gates listed in pending_gates before native settlement.";
const FOLLOWUP_SETTLEMENT: &str = "exact native follow-up settlement";
const FOLLOWUP_STATUS_UNAVAILABLE: &str =
    "native follow-up status unavailable; recover the original dispatch";
const DISPATCH_OWNERSHIP_UNAVAILABLE: &str =
    "dispatch ownership unavailable; recover the original dispatch";
const DELEGATED_WORK_EVIDENCE: &str =
    "reconcile assigned and remaining work; native follow-ups require owner settlement";
const VALIDATION_EVIDENCE: &str =
    "succeeded with matching validation_receipt_id for this check only, not behavioral verification";
const WORKER_PROOF_EVIDENCE: &str =
    "verified with matching worker_proof for source acquisition only";
const DISPOSITION_EVIDENCE: &str = "verified or no_defect with evidence";
const CHECKLIST_EVIDENCE: &str = "completed requirement and all mapped descendants";

impl InventoryItem {
    /// Direct, compact, pending and conflict receipts must agree, including
    /// after replay. Never derive authority from requirement or evidence prose.
    pub(in crate::plan_store) fn display_disposition(
        &self,
        id: &str,
        disposition: &InventoryDisposition,
    ) -> (serde_json::Value, EvidenceScope) {
        use serde_json::json;
        if !disposition.status.closes() {
            return (json!(disposition.status), EvidenceScope::ReportOnly);
        }
        match self.retained_binding(disposition) {
            RetainedBinding::Check { .. } =>
                (json!(ValidationTerminalStatus::Succeeded), EvidenceScope::CheckOnly),
            RetainedBinding::Source(_) =>
                (json!(disposition.status), EvidenceScope::SourceAcquisition),
            RetainedBinding::Invalid =>
                (json!(InventoryStatus::Unverified), EvidenceScope::ReportOnly),
            RetainedBinding::Unbound if self.unlaunched =>
                (json!(StepStatus::Completed), EvidenceScope::NotLaunched),
            RetainedBinding::Unbound if self.native_followup || self.spawn.is_some()
                || id.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|key| key.starts_with(DELEGATION_ID_PREFIX)) =>
                (json!(StepStatus::Completed), EvidenceScope::DeliveryOnly),
            RetainedBinding::Unbound => (json!(disposition.status), EvidenceScope::ReportOnly),
        }
    }
}

impl PlanLineage {
    /// Receipt-only guidance for an exhausted checklist, including a pin- or
    /// inventory-only plan. Never treat absence of a row as proof of completion.
    pub fn pending_with_followups(
        &self,
        unresolved: &[String],
        followups: Option<&BTreeMap<String, FollowupStatus>>,
    ) -> BTreeMap<String, serde_json::Value> {
        let mapped = mapped_requirement_ids(&self.step_requirements);
        unresolved.iter().map(|id| {
            let Some(row) = self.requirements.get(id) else {
                return (id.clone(), serde_json::json!({
                    "kind": Kind::Lineage, "owner": Owner::PlanStore, "source": null,
                    "required_evidence": PLAN_LINEAGE_GAP_TEXT, "next_operation": NextOperation::RecoverHistory,
                }));
            };
            let detail = if let Some(item) = &row.inventory {
                // Keep the qualified obligation ID as the disposition key:
                // external IDs can themselves start with "inventory:".
                let external = id.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(id);
                let mut detail = self.render_inventory_row(id, row, item);
                let followup = followups.and_then(|rows| rows.get(external));
                let (kind, owner, evidence, operation) = if item.native_followup || followup.is_some() {
                    let followup = followup.filter(|status| status.observed());
                    let (evidence, operation) = match followup {
                        Some(status) if status.requires_handoff() => (
                            FOLLOWUP_CANNOT_SETTLE,
                            NextOperation::ReportGap,
                        ),
                        Some(status) if status.needs_gate_review() => (
                            FOLLOWUP_NEEDS_GATE_REVIEW,
                            NextOperation::ReviewGates,
                        ),
                        Some(_) => (FOLLOWUP_SETTLEMENT, NextOperation::AwaitOwner),
                        None => (FOLLOWUP_STATUS_UNAVAILABLE, NextOperation::RecoverHistory),
                    };
                    if let Some(status) = followup {
                        detail["followup"] = serde_json::json!(status);
                    }
                    let owner = if operation == NextOperation::ReviewGates { Owner::Parent } else { Owner::NativeFollowup };
                    (Kind::Delegation, owner, evidence, operation)
                } else if external.starts_with(DELEGATION_ID_PREFIX) && followups.is_none() {
                    (Kind::Delegation, Owner::PlanStore, DISPATCH_OWNERSHIP_UNAVAILABLE, NextOperation::RecoverHistory)
                } else if external.starts_with(DELEGATION_ID_PREFIX) {
                    (Kind::Delegation, Owner::Parent, DELEGATED_WORK_EVIDENCE, NextOperation::InventoryDispositions)
                } else if item.validation_argv.is_some() {
                    (Kind::Inventory, Owner::Agent, VALIDATION_EVIDENCE, NextOperation::InventoryDispositions)
                } else if item.worker_evidence.is_some() {
                    (Kind::Inventory, Owner::Agent, WORKER_PROOF_EVIDENCE, NextOperation::InventoryDispositions)
                } else {
                    (Kind::Inventory, Owner::Agent, DISPOSITION_EVIDENCE, NextOperation::InventoryDispositions)
                };
                detail["kind"] = serde_json::json!(kind);
                detail["owner"] = serde_json::json!(owner);
                detail["source"] = external.into();
                detail["required_evidence"] = evidence.into();
                detail["next_operation"] = serde_json::json!(operation);
                detail
            } else {
                let kind = if id.starts_with(APPROVED_PLAN_ID_PREFIX) {
                    Kind::ApprovedPlan
                } else if row.source.is_some() {
                    Kind::Pin
                } else {
                    Kind::Checklist
                };
                let operation = if kind == Kind::Pin || mapped.contains(id.as_str()) {
                    NextOperation::Resolve
                } else {
                    NextOperation::PlanContinues
                };
                serde_json::json!({
                    "kind": kind, "owner": Owner::Agent, "source": row.source, "requirement": row.text,
                    "required_evidence": CHECKLIST_EVIDENCE,
                    "next_operation": operation,
                })
            };
            (id.clone(), detail)
        }).collect()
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

        let targets = required.iter().map(|id| self.inventory_entry(id))
            .chain(dispositions.iter().map(|id| {
                Self::qualified_inventory_entry(&self.requirements, id)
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

    fn render_inventory_row(
        &self,
        id: &str,
        requirement: &PlanRequirement,
        item: &InventoryItem,
    ) -> serde_json::Value {
        let mut row = serde_json::json!({"requirement": requirement.text});
        if item.native_followup {
            row["native_followup"] = serde_json::Value::Bool(true);
        }
        if let Some(identity) = &item.validation_argv {
            row["validation_argv"] = serde_json::json!(identity);
        }
        if let Some(requirement) = &item.worker_evidence {
            row["worker_evidence"] = serde_json::json!(requirement);
        }
        if let Some(reference) = self.authorized_supersession(id) {
            row["disposition"] = serde_json::json!({
                "status": super::super::lineage::RequirementState::Superseded,
                "evidence": requirement.superseded_reason, "source": reference["source"],
            });
        } else if let Some(disposition) = &item.disposition {
            let (status, scope) = item.display_disposition(id, disposition);
            row["disposition"] = serde_json::json!(disposition);
            row["disposition"]["status"] = status;
            row["disposition"]["evidence_scope"] = serde_json::json!(scope);
        }
        row
    }
}
