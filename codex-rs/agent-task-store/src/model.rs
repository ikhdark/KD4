//! The task record that joins them: attempt, actor, binding, dependency and AgentTask types, plus the task_wire_enum macro.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use crate::StoreError;
use crate::StoreResult;

// Keep persisted spellings, schema choices and metric labels on the same declaration.
macro_rules! task_wire_enum {
    ($(#[$meta:meta])* pub enum $name:ident {
        $($(#[$attr:meta])* $variant:ident => $wire:literal),+ $(,)?
    }) => {
        $(#[$meta])*
        pub enum $name {
            $($(#[$attr])* #[serde(rename = $wire)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }
        }
    };
}

mod assignment;
pub(crate) mod delegation;
mod evidence;
mod gate;
mod observation;
mod receipt;
mod relation;
mod wake;

pub use assignment::*;
pub use evidence::*;
pub use gate::AgentGate;
pub use gate::GateKind;
pub use gate::GateStatus;
pub use observation::DEFAULT_OBSERVATION_LIMIT;
pub use observation::MAX_OBSERVATION_LIMIT;
pub use observation::ObservationKind;
pub use observation::RuntimeObservation;
pub use observation::delivery_recovery_turn;
pub use observation::parent_delivery_origin;
pub use receipt::AgentReceipt;
pub use receipt::AgentStatusClaim;
pub use receipt::CriterionResult;
pub use receipt::CriterionStatus;
pub use receipt::DeclaredChange;
pub use receipt::HostLayouts;
pub use receipt::ReceiptDraft;
pub use receipt::ReportReads;
pub use relation::AssignmentRelation;
pub use relation::AttemptRef;
pub use relation::AttemptReview;
pub use relation::ReviewAgreement;
pub use relation::ReviewTally;
pub use wake::MAX_WAKE_EVENTS_PER_READ;
pub use wake::MAX_WAKE_EVENTS_PER_ROOT;
pub use wake::WakeEvent;
pub use wake::WakeRead;
pub(crate) use observation::PARENT_DELIVERY_SUFFIX;

pub const MAX_VALIDATION_CALLS_PER_TASK: usize = 100;
pub const DEFAULT_WORKSPACE_LEASE_SECONDS: i64 = 120;

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum AttemptState {
        Active => "active",
        Completed => "completed",
        NeedsMain => "needs_main",
        Violated => "violated",
        Abandoned => "abandoned",
    }
}

impl AttemptState {
    pub fn is_terminal(self) -> bool {
        self != Self::Active
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Attempt {
    pub attempt_id: AttemptId,
    pub assignment_id: AssignmentId,
    pub ordinal: u8,
    pub amendment: Option<AttemptAmendment>,
    pub state: AttemptState,
    pub created_at: DateTime<Utc>,
    pub sealed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskActor {
    /// Trusted home-wide maintenance only; never construct from a model tool.
    Root,
    RootSession(String),
    Attempt(AttemptId),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceActorKind {
    Root,
    Typed,
    External,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    Active,
    Expired,
    Released,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct WorkspaceManifestEntry {
    pub path: String,
    pub content_hash: Option<String>,
    pub existed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkspaceTaskStatus {
    pub last_progress_at: Option<DateTime<Utc>>,
    pub lease_state: Option<LeaseState>,
    pub pending_gates: Vec<GateKind>,
    pub stale_reason: Option<String>,
    pub next_required_action: Option<String>,
    pub nudge_sent_at: Option<DateTime<Utc>>,
}

impl TaskActor {
    pub(crate) fn require_root(&self) -> StoreResult<()> {
        match self {
            Self::Root | Self::RootSession(_) => Ok(()),
            Self::Attempt(_) => Err(StoreError::RootAuthorityRequired),
        }
    }

    pub(crate) fn require_root_for(&self, root_session_id: &str) -> StoreResult<()> {
        self.require_root()?;
        if let Self::RootSession(root) = self
            && root != root_session_id
        {
            return Err(StoreError::RootSessionMismatch {
                expected: root.clone(),
                requested: root_session_id.to_string(),
            });
        }
        Ok(())
    }
}

/// Atomic outcome of one nonproductive-assignment recovery evaluation.
#[doc(hidden)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NonproductiveRecovery {
    NotEligible,
    Recovered(Box<AgentReceipt>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentTaskBindingDraft {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub agent_path: String,
    pub task_name: String,
    pub thread_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentTaskBinding {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub root_session_id: String,
    pub agent_path: String,
    pub task_name: String,
    pub thread_id: Option<String>,
    pub bound_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyState {
    Unknown,
    SelfReference,
    Cyclic,
    Incomplete,
    Blocked,
    Failed,
    Violated,
    Abandoned,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyBlocker {
    pub assignment_id: AssignmentId,
    pub state: DependencyState,
    pub detail: String,
}

/// The exact successful prerequisite admitted with an assignment, not a claim
/// that it remains accepted or that its filesystem inputs remain current.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyAdmission {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub receipt_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentTask {
    pub assignment: Assignment,
    /// Empty when the assignment declared no dependency.
    pub dependency_admissions: Vec<DependencyAdmission>,
    /// Current durable prerequisite authority at this read, not filesystem freshness.
    pub dependency_blockers: Vec<DependencyBlocker>,
    pub current_attempt: Attempt,
    pub gates: Vec<AgentGate>,
    pub receipt: Option<AgentReceipt>,
    pub validation_calls: Vec<ValidationCall>,
    /// Derived at this read, not durable proof or a reusable freshness receipt.
    pub criterion_assessments: Vec<CriterionAssessment>,
    /// Derived from this snapshot only. A lookup of an exact attempt leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_coverage: Option<codex_verification::delegation::DelegationCoverage>,
    pub workspace_status: WorkspaceTaskStatus,
    pub observations: Vec<RuntimeObservation>,
}

impl AgentTask {
    /// Whether the root may amend the current attempt now.
    pub fn is_correctable(&self) -> bool {
        let review = self.gates.iter().find(|gate| gate.kind == GateKind::Review).map(|gate| gate.status);
        self.assignment.require_correctable(&self.current_attempt, review).is_ok()
    }

    /// Explicit source policies use the host's acquisition applicability at
    /// this read. Other criteria retain their existing reported-result meaning.
    pub fn criterion_is_satisfied(&self, id: &str) -> bool {
        let Some(receipt) = self.receipt.as_ref().filter(|receipt| {
            receipt.supports_current_contract(&self.assignment, &self.current_attempt)
        }) else {
            return false;
        };
        let criteria = self.assignment.effective_criteria(self.current_attempt.amendment.as_ref());
        let Some(criterion) = criteria.iter().find(|criterion| criterion.id == id) else {
            return false;
        };
        if criterion.evidence_policy.kind != CriterionEvidenceRequirement::ReportOnly {
            return delegation::has_evidence(&self.criterion_assessments, id);
        }
        receipt.criterion_results.iter()
            .any(|result| result.criterion_id == id && result.status == CriterionStatus::Passed)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTaskAuthorization {
    pub assignment: Assignment,
    pub repo_root: String,
    pub root_session_id: String,
    pub current_attempt: Attempt,
}
