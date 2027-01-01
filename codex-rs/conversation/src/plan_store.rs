//! The locked plan state: PlanStore, PlanState, StagedPlanUpdate, the sampling fence, the revision digest entry points and the commit effect.

mod checklist;
mod coverage;
mod history;
mod inventory;
mod later_messages;
mod lineage;
mod scope;
mod staging;
mod step_graph;
mod execution_snapshot;
mod host_edits;
mod tool_request;
mod repair_rows;
mod removed_steps;
mod delivery_scope;
mod withdrawal;
mod withdrawal_order;

pub use crate::plan_store::repair_rows::quoted_step;
pub use history::PlanHistoryReplay;

use history::LineageDigest;
use history::PlanLineageDelta;
use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
pub use coverage::PlanDelegationObservations;
pub use coverage::PlanSpawnBinding;
pub use execution_snapshot::PlanExecutionSnapshot;
pub use execution_snapshot::STEPS_THAT_CANNOT_GO_ON;
pub use inventory::InventoryUpdate;
pub use later_messages::LaterMessages;
pub use lineage::PlanLineage;
pub use lineage::PlanObligationSummary;
pub use lineage::RestoredPlanLineage;
pub use scope::PlanInputReference;
pub use scope::PlanScopeInputs;
pub use step_graph::AddedStep;
pub use step_graph::StepStates;
pub use tool_request::PlanStatusUpdate;
pub use tool_request::PlanStepArg;
pub use tool_request::PlanToolArgs;
pub use withdrawal::WithdrawnWork;
use coverage::DELEGATION_ID_PREFIX;
use inventory::INVENTORY_ID_PREFIX;
use inventory::InventoryDisposition;
use inventory::InventoryItem;
use lineage::APPROVED_PLAN_ID_PREFIX;
use lineage::PLAN_LINEAGE_GAP_TEXT;
use lineage::PlanRequirement;
use lineage::mapped_requirement_ids;
use step_graph::StepDetails;
use withdrawal::Withdrawal;
use withdrawal_order::WithdrawalOrder;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStoreUpdate {
    pub current: UpdatePlanArgs,
    pub effect: PlanUpdateEffect,
    pub lineage: Arc<PlanLineage>,
}

#[derive(Debug, Clone, Default)]
struct PlanState {
    plan: Option<UpdatePlanArgs>,
    lineage: Arc<PlanLineage>,
    withdrawal_order: Arc<WithdrawalOrder>,
    durably_published: bool,
    history_head: Option<String>,
    lineage_digest: LineageDigest,
    derived: std::sync::Arc<PlanDerived>,
    /// What the user wrote while this plan was open.
    later_messages: LaterMessages,
    /// Replaced whenever a position can mean another step than before.
    rows: std::sync::Arc<()>,
    /// Earlier revisions with the same rows at the same positions.
    same_rows: std::collections::VecDeque<String>,
    /// What the sampling step whose call wrote out exactly these rows had read. It knows their
    /// positions without reading them back.
    rows_author: Option<std::sync::Arc<()>>,
    /// The same for an update that is being staged.
    staged_author: Option<std::sync::Arc<()>>,
}

/// Scripts change one checklist a few times before they read it again.
const REMEMBERED_REVISIONS: usize = 32;


/// Derived views share the immutable owner revision, never durable authority.
/// An update detaches this cache before changing either plan or lineage.
#[derive(Debug, Default)]
struct PlanDerived {
    revision: std::sync::OnceLock<String>,
    // The execution projection excludes description changes. Its full CAS
    // revision is filled from the current owner when returning the snapshot.
    execution: std::sync::Arc<std::sync::OnceLock<Option<PlanExecutionSnapshot>>>,
}

/// The rows that one sampling step could read, by identity. Positions that it names refer to them.
#[derive(Debug, Clone)]
pub struct PlanSamplingRevision {
    rows: std::sync::Arc<()>,
}

impl PlanState {
    /// `before` is the state that this one replaces.
    fn remember_rows(&mut self, before: &Self) {
        let kept = match (&before.plan, &self.plan) {
            (Some(before), Some(now)) => same_steps(&before.plan, now.plan.iter().map(|item| &item.step)),
            _ => false,
        };
        let author = self.staged_author.take();
        if !kept {
            self.rows = Arc::new(());
            self.same_rows.clear();
            self.rows_author = author;
        } else if before.revision() != self.revision() {
            self.same_rows.push_back(before.revision().to_owned());
            if self.same_rows.len() > REMEMBERED_REVISIONS {
                self.same_rows.pop_front();
            }
        }
    }

    /// Whether the rows still stand where they stood at this revision. A copied identity can
    /// lose its tail; 16 characters still name one revision.
    fn has_rows_of(&self, revision: &str) -> bool {
        revision.get(..16).is_some_and(|prefix| {
            self.revision().starts_with(prefix) || self.same_rows.iter().any(|known| known.starts_with(prefix))
        })
    }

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
    /// Present when this update completes the last step.
    pub later_messages: Option<LaterMessages>,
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
        if let Some(next) = next.as_mut() {
            next.remember_rows(&current);
        }
        let checkpoint_identity = current.history_head.is_none().then(uuid::Uuid::now_v7);
        Self {
            current, next, changes, checkpoint_identity, record_id: Default::default(), update,
            later_messages: None,
        }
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
            rows: std::sync::Arc::clone(&current.rows),
        }
    }

    pub async fn publication_guard(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.publication.acquire().await
            .unwrap_or_else(|_| unreachable!("plan publication never closes"))
    }

    pub async fn tool_needs_scope_inputs(&self, args: &PlanToolArgs) -> bool {
        let current = self.current.lock().await;
        args.needs_scope_inputs(&current)
    }

    /// Retain the immutable requirements without cloning the plan or holding its lock across asynchronous evidence collection.
    pub async fn delivery_lineage(&self) -> Arc<PlanLineage> {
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
        let RestoredPlanLineage { lineage, history_head, withdrawal_order, later_messages } = lineage.unwrap_or_else(|| {
            if plan.is_some() {
                return RestoredPlanLineage::with_gap(plan.as_ref());
            }
            RestoredPlanLineage {
                lineage: Arc::new(PlanLineage::default()),
                history_head: None,
                withdrawal_order: Default::default(),
                later_messages: Default::default(),
            }
        });
        let lineage_digest = LineageDigest::from_lineage(&lineage);
        *current = PlanState {
            plan,
            lineage,
            withdrawal_order,
            later_messages,
            durably_published: history_head.is_some(),
            history_head,
            lineage_digest,
            ..Default::default()
        };
        found
    }

    fn commit(current: &mut PlanState, next: UpdatePlanArgs) -> PlanStoreUpdate {
        let effect = match current.plan.as_ref() {
            None => PlanUpdateEffect::Initial,
            Some(previous) if previous == &next => PlanUpdateEffect::NoOp,
            Some(previous) if previous.plan == next.plan => PlanUpdateEffect::ExplanationOnly,
            Some(previous) if same_steps(&previous.plan, next.plan.iter().map(|item| &item.step)) => PlanUpdateEffect::StatusOnly,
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

/// Whether the checklist keeps the same steps in the same order, so that it
/// changes at most in statuses, continuations or explanation.
fn same_steps<'a>(previous: &[PlanItemArg], next: impl Iterator<Item = &'a String>) -> bool {
    previous.iter().map(|item| &item.step).eq(next)
}
