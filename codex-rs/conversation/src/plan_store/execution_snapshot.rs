//! Owns the derived plan view that turn execution uses to decide completion.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_agent_task_store::PlanWorkerProofTarget;
use codex_agent_task_store::VerifiedPlanWorkerProof;
use sha2::Digest;
use sha2::Sha256;
use codex_protocol::plan_tool::StepStatus;

use super::PlanDelegationObservations;
use super::PlanStore;
use super::digest_plan_wire;
use super::APPROVED_PLAN_ID_PREFIX;
use super::lineage::PLAN_LINEAGE_GAP_ID;
use super::lineage::PLAN_LINEAGE_GAP_TEXT;
use super::lineage::PlanLineage;
use super::lineage::PlanObligationSummary;
use super::scope::PlanInputReference;

const STATUS_AND_RESOLUTION: &str = concat!(
    "For fulfilled resolve rows, use the obligation ID in update_plan.resolve with plan_revision as expected_revision. ",
    "Finish mapped unfinished steps first or in the same update; use their step IDs in set[].step_id. ",
    "When no step status changes are needed, use only resolve and expected_revision. ",
    "For plan.continues, carry the exact orphan obligation into replacement coverage; do not resolve it directly. ",
    "Use the qualified obligation ID for inventory.dispositions, in a separate update and only with the required evidence. ",
    "Recover missing lineage from the plan owner; if unavailable, report the gap. No route grants permission or proves closure.",
);
const STALE_COMMAND: &str = concat!(
    "Do not cite the stale receipt. Recover a matching current successful native validation_receipt_id first. ",
    "Only if none is available, the original check is still eligible, and current authorization permits execution, ",
    "repeat exactly the original check in its authorized environment. Record only a matching current receipt as succeeded; otherwise leave open.",
);
const STALE_WORKER: &str = concat!(
    "Do not cite the stale worker proof or rerun a command for this row. ",
    "Only the authorized root can reconcile this assignment and cite a qualifying current sealed source-inspection proof for the same criterion. ",
    "If the original attempt is superseded, inspect the current assignment before selecting proof. Recover or request correction only through the owning root; this row grants no authority.",
);
const INVALID_BINDING: &str =
    "The historical claim is incompatible with the inventory policy. Do not replay or reuse it; inspect the registered policy and obtain admissible evidence if authorized, or leave the row unresolved.";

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
    repair_lineage: Arc<PlanLineage>,
    repair_steps: Arc<[(String, StepStatus)]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanValidationReceipt {
    pub obligation_id: String,
    pub requirement: String,
    pub evidence: PlanValidationEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanValidationEvidence {
    Command { argv: Vec<String>, artifact_id: String },
    Worker(Box<VerifiedPlanWorkerProof>),
    InvalidBinding,
}

impl PlanValidationReceipt {
    pub fn artifact_id(&self) -> Option<&str> {
        match &self.evidence {
            PlanValidationEvidence::Command { artifact_id, .. } => Some(artifact_id),
            _ => None,
        }
    }

    pub fn worker_target(&self) -> Option<&PlanWorkerProofTarget> {
        match &self.evidence {
            PlanValidationEvidence::Worker(proof) => Some(&proof.target),
            _ => None,
        }
    }

    fn repair_advice(&self, reason: Option<&str>) -> serde_json::Value {
        use serde_json::json;
        match &self.evidence {
            PlanValidationEvidence::Command { argv, artifact_id } => json!({
                "stale_command_receipt_id": artifact_id,
                "inspect_retained_receipt_owner": {
                    "tool": "read_file",
                    "arguments": {
                        "path": crate::RESUME_STATE_LOCATOR,
                        "resume_filter": {"artifact_id": artifact_id},
                    },
                },
                "original_argv": argv,
                "reason": reason,
                "next_action": STALE_COMMAND,
            }),
            PlanValidationEvidence::Worker(proof) => json!({
                "stale_worker_proof": proof.target,
                "reason": reason,
                "inspect_original_attempt": super::inventory::agent_task_get(json!({
                    "assignment_id": proof.target.assignment_id,
                    "attempt_id": proof.target.attempt_id,
                })),
                "inspect_current_assignment": super::inventory::agent_task_get(json!({
                    "assignment_id": proof.target.assignment_id,
                })),
                "next_action": STALE_WORKER,
            }),
            PlanValidationEvidence::InvalidBinding => json!({
                "invalid_binding": true,
                "reason": reason,
                "next_action": INVALID_BINDING,
            }),
        }
    }
}

impl PlanExecutionSnapshot {
    /// A raw input anchor accounts for intent, not an independently actionable task.
    pub fn is_input_pin(&self, id: &str) -> bool {
        id.starts_with("pin-") && self.original_input_sources.contains_key(id)
    }

    pub fn completion_work_ids(&self) -> impl Iterator<Item = &str> {
        self.obligations.unresolved.iter().map(String::as_str).filter(|id| !self.is_input_pin(id))
    }

    /// Affect current acceptance only. Do not rewrite the published plan revision or
    /// erase the original disposition/receipt from the durable plan lineage.
    pub fn reopen_stale_validation(&mut self, receipt: &PlanValidationReceipt) {
        // A lineage gap is always reported first, before the ordered requirement IDs.
        let open = &self.obligations.unresolved;
        let start = usize::from(open.first().is_some_and(|id| id == PLAN_LINEAGE_GAP_ID));
        let Err(index) = open[start..].binary_search(&receipt.obligation_id) else {
            return;
        };
        let obligations = Arc::make_mut(&mut self.obligations);
        obligations.completed -= 1;
        obligations.unresolved.insert(start + index, receipt.obligation_id.clone());
        Arc::make_mut(&mut self.requirement_texts)
            .insert(receipt.obligation_id.clone(), receipt.requirement.clone());
        Arc::make_mut(&mut self.completed_requirement_ids).remove(&receipt.obligation_id);
        self.stale_validation_ids.insert(receipt.obligation_id.clone());
    }

    pub fn repair_lineage(&self) -> &PlanLineage {
        &self.repair_lineage
    }

    /// Complete current inventory for a refused answer or seal. This is a
    /// correction locator, not a request to close every listed row.
    pub fn open_work_repair(
        &self,
        delegations: &PlanDelegationObservations,
    ) -> serde_json::Value {
        use serde_json::json;
        let mut rows = self.repair_lineage.pending_with_delegations(
            &self.obligations.unresolved,
            delegations,
        );
        let unfinished_steps = self.repair_steps.iter().enumerate()
            .filter(|(_, (_, status))| *status != StepStatus::Completed)
            .map(|(index, (id, status))| {
                for requirement in self.repair_lineage.step_requirements.get(id).into_iter().flatten() {
                    if let Some(row) = rows.get_mut(requirement) {
                        if row["unfinished_step_ids"].is_null() {
                            row["unfinished_step_ids"] = json!([]);
                        }
                        if let Some(ids) = row["unfinished_step_ids"].as_array_mut() {
                            ids.push(json!(id));
                        }
                    }
                }
                json!({"index": index, "step_id": id, "status": status})
            })
            .collect::<Vec<_>>();
        for row in rows.values_mut().filter_map(serde_json::Value::as_object_mut) {
            // Existing requirement prose and historical dispositions are not
            // needed to route any ID and can dwarf its actionable locator.
            row.remove("requirement");
            row.remove("disposition");
        }
        for receipt in self.validation_receipts.iter()
            .filter(|receipt| self.stale_validation_ids.contains(&receipt.obligation_id))
        {
            if let Some(row) = rows.get_mut(&receipt.obligation_id) {
                row["stale_validation"] = receipt.repair_advice(
                    self.stale_validation_reasons.get(&receipt.obligation_id).copied(),
                );
            }
        }
        json!({
            "plan_revision": self.revision,
            "status_and_resolution": STATUS_AND_RESOLUTION,
            "unfinished_steps": unfinished_steps,
            "open_obligations": rows,
        })
    }
}

impl PlanStore {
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
                    validation_receipts: lineage.completed_validation_receipts().collect(),
                    stale_validation_ids: BTreeSet::new(),
                    stale_validation_reasons: BTreeMap::new(),
                    changed_validation_dependencies: BTreeSet::new(),
                    repair_lineage: if std::ptr::eq(lineage, current.lineage.as_ref()) {
                        Arc::clone(&current.lineage)
                    } else {
                        Arc::new(lineage.clone())
                    },
                    repair_steps: plan.plan.iter()
                        .map(|step| (lineage.step_id(&step.step), step.status)).collect(),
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
}
