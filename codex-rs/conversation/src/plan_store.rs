mod checklist;
mod coverage;
mod history;
mod host_pins;
mod inventory;
mod lineage;
mod scope;
pub use scope::APPROVE_REDUCTION_INDEX;
mod staging;

pub use checklist::quoted_step;
pub use history::PlanHistoryReplay;

use history::LineageDigest;
use history::PlanLineageDelta;
use codex_protocol::plan_tool::InventoryStatus;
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
use std::sync::Arc;
use tokio::sync::Mutex;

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
#[serde(deny_unknown_fields)]
pub struct PlanLineage {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    requirements: BTreeMap<String, PlanRequirement>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_requirements: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_identities: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    resolved_requirements: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    step_revisions: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    accepted_supersessions: BTreeMap<String, serde_json::Value>,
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
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScopeReductionReceipt {
    source: PlanInputReference,
    question_id: String,
}

use codex_agent_task_store::{AssignmentId, PlanWorkerProofTarget, VerifiedPlanWorkerProof};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerEvidenceRequirement {
    assignment_id: AssignmentId,
    criterion_id: String,
    requirement: String,
}

/// Host-only binding of a sender's dispatch to its assignment. Unlike a
/// follow-up, the parent can reconcile a spawn with a corrected current attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSpawnBinding {
    pub sender_thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub assignment_id: AssignmentId,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct InventoryItem {
    // The typed follow-up owner, not model-supplied inventory evidence,
    // settles this row. Persist before accepting the mailbox side effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_followup: bool,
    /// Set only by the dispatch owner, never by an inventory disposition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unlaunched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spawn: Option<PlanSpawnBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disposition: Option<InventoryDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    validation_argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_evidence: Option<WorkerEvidenceRequirement>,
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
    status: inventory::DispositionStatus,
    evidence: String,
    validation_receipt_id: Option<String>,
    worker_proof: Option<PlanWorkerProofTarget>,
}

/// Derived checklist state, never a validation or publication receipt. Keeping
/// the unresolved IDs separate avoids reconstructing obligations from prose.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanObligationSummary {
    pub completed: usize,
    pub superseded: usize,
    pub unresolved: Vec<String>,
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
    derived: std::sync::Arc<PlanDerived>,
    /// The sampling step that made every change since its fence was captured,
    /// each with a status-only effect on the checklist, ignoring hidden delegation coverage.
    sampling_owner: Option<std::sync::Arc<()>>,
    /// Changes on every visible edit, but not on hidden delegation coverage.
    checklist_observation: std::sync::Arc<()>,
    /// Exact closure accepted from the immediately preceding revision and still
    /// owned by this live state. Never reconstructed from rollout prose.
    last_closure: Option<[u8; 32]>,
    /// Revisions held across host delegation coverage and steering pins.
    /// Those edits leave checklist rows, step IDs and step revisions intact;
    /// an actual tool edit clears these predecessors.
    delegation_predecessors: Vec<String>,
    /// Last host settlement for each inventory row in this predecessor window.
    delegation_settled_at: BTreeMap<String, u64>,
    host_generation: u64,
    /// Host edits and replay do not return an update_plan receipt to the model.
    host_pins: Option<Arc<host_pins::HostPins>>,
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
    host_pins: Option<Arc<host_pins::HostPins>>,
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
    #[serde(skip)]
    pub checked_delivery: bool,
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



/// Native `update_plan` result for the model.
#[derive(Serialize)]
pub struct PlanToolResponse {
    pub current_plan: UpdatePlanArgs,
    pub obligations: PlanObligationSummary,
    pub completion_authority: String,
    #[serde(skip_serializing_if = "PlanLineage::is_empty")]
    pub lineage: PlanLineage,
    /// Model results project active lineage; durable snapshots retain history.
    pub lineage_complete: bool,
    pub revision: String,
    pub step_ids: Vec<String>,
    pub message: String,
    pub effect: String,
    pub no_progress: bool,
}

/// Canonical lineage already prepared for the matching restored checklist.
#[derive(Debug)]
pub struct RestoredPlanLineage {
    lineage: Arc<PlanLineage>,
    history_head: Option<String>,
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

const CHECKLIST_COMPLETION_AUTHORITY: &str = "checklist_only";

pub fn checklist_completion_authority() -> String {
    CHECKLIST_COMPLETION_AUTHORITY.to_string()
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

fn plan_step_id(step: &str) -> String {
    hex::encode(Sha256::digest(step.as_bytes()))[..16].to_string()
}

/// Authoritative session-local checklist state.
#[derive(Debug)]
pub struct PlanStore {
    current: Mutex<PlanState>,
    /// Orders durable publication and client notification without taking a workspace writer.
    publication: tokio::sync::Semaphore,
}

impl Default for PlanStore {
    fn default() -> Self {
        Self {
            current: Mutex::default(),
            publication: tokio::sync::Semaphore::new(1),
        }
    }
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
            if !PlanLineage::requirement_completed(next)
                || self.current.lineage.requirements.get(id).is_some_and(PlanLineage::requirement_completed)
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
                .then_some((id, step.status))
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

type ScopeReduction = (ScopeReductionReceipt, BTreeMap<String, String>);

impl PlanStore {
    pub async fn sampling_revision(&self) -> PlanSamplingRevision {
        let current = self.current.lock().await;
        PlanSamplingRevision {
            state: std::sync::Arc::clone(&current.derived),
            step: std::sync::Arc::new(()),
            checklist: std::sync::Arc::clone(&current.checklist_observation),
            host_pins: current.host_pins.clone(),
        }
    }

    pub async fn publication_guard(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.publication.acquire().await
            .unwrap_or_else(|_| unreachable!("plan publication never closes"))
    }



    /// Merge authenticated pins into the same scope view returned by native
    /// clarification and checked by plan updates. Call under the history gate.
    pub async fn include_retained_input_sources(&self, inputs: &mut PlanScopeInputs) {
        inputs.include_retained_sources(&self.current.lock().await.lineage);
    }

    pub async fn tool_needs_scope_inputs(&self, args: &PlanToolArgs) -> bool {
        if args.set.is_some() {
            return args.checked_delivery;
        }
        let current = self.current.lock().await;
        args.needs_scope_inputs(&current)
    }

    /// Retain the immutable requirements without cloning the plan or holding its lock across review.
    pub async fn review_lineage(&self) -> Arc<PlanLineage> {
        Arc::clone(&self.current.lock().await.lineage)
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


    pub async fn snapshot_with_lineage(&self) -> Option<(UpdatePlanArgs, PlanLineage)> {
        let current = self.current.lock().await;
        let (plan, lineage) = (current.plan.clone()?, Arc::clone(&current.lineage));
        drop(current);
        Some((plan, lineage.as_ref().clone()))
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
        let RestoredPlanLineage { lineage, history_head } = lineage.unwrap_or_else(|| {
            if plan.is_some() {
                return RestoredPlanLineage::with_gap(plan.as_ref(), None);
            }
            RestoredPlanLineage {
                lineage: Arc::new(PlanLineage::default()),
                history_head: None,
            }
        });
        let lineage_digest = LineageDigest::from_lineage(&lineage);
        *current = PlanState {
            plan,
            lineage,
            durably_published: history_head.is_some(),
            history_head,
            lineage_digest,
            ..Default::default()
        };
        current.refresh_host_pins();

        found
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
