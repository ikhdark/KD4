//! The locked plan state: PlanStore, PlanState, StagedPlanUpdate, the sampling fence, the revision digest entry points and the commit effect.

mod checklist;
mod coverage;
mod history;
mod host_pins;
mod inventory;
mod lineage;
mod scope;
pub use crate::plan_store::scope_reduction::APPROVE_REDUCTION_INDEX;
mod staging;
mod execution_snapshot;
mod host_edits;
mod scope_reduction;
mod tool_request;
mod tool_response;
mod conflict_view;
mod repair_rows;
mod removed_steps;
mod review_scope;

pub use crate::plan_store::repair_rows::quoted_step;
pub use history::PlanHistoryReplay;

use history::LineageDigest;
use history::PlanLineageDelta;
use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
pub use coverage::PlanSpawnBinding;
pub use execution_snapshot::PlanExecutionSnapshot;
pub use execution_snapshot::PlanValidationEvidence;
pub use execution_snapshot::PlanValidationReceipt;
pub use inventory::InventoryUpdate;
pub use lineage::PlanLineage;
pub use lineage::PlanObligationSummary;
pub use lineage::RestoredPlanLineage;
pub use scope::PinnedRequirementArg;
pub use scope::PlanInputReference;
pub use scope::PlanScopeInputs;
pub use scope_reduction::SCOPE_REDUCTION_QUESTION_PREFIX;
pub use tool_request::PlanStatusUpdate;
pub use tool_request::PlanStepArg;
pub use tool_request::PlanToolArgs;
pub use tool_request::SupersededStep;
pub use tool_response::PlanToolResponse;
pub use tool_response::checklist_completion_authority;
use coverage::DELEGATION_ID_PREFIX;
use inventory::INVENTORY_ID_PREFIX;
use inventory::InventoryDisposition;
use inventory::InventoryItem;
use lineage::APPROVED_PLAN_ID_PREFIX;
use lineage::PLAN_LINEAGE_GAP_TEXT;
use lineage::PlanRequirement;
use lineage::mapped_requirement_ids;
use scope_reduction::ScopeReductionReceipt;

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

use codex_agent_task_store::AssignmentId;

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
