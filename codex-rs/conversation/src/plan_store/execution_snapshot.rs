//! Owns the derived plan view that turn execution uses to decide completion.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_agent_task_store::PlanWorkerProofTarget;
use codex_agent_task_store::VerifiedPlanWorkerProof;
use sha2::Digest;
use sha2::Sha256;

use super::PlanStore;
use super::digest_plan_wire;
use super::lineage::APPROVED_PLAN_ID_PREFIX;
use super::lineage::PLAN_LINEAGE_GAP_ID;
use super::lineage::PLAN_LINEAGE_GAP_TEXT;
use super::lineage::PlanLineage;
use super::lineage::PlanObligationSummary;
use super::scope::PlanInputReference;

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
}

impl PlanExecutionSnapshot {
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
