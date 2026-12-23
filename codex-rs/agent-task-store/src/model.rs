use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeSet;

use crate::AssignmentId;
use crate::AttemptId;
use crate::MutationEventId;
use crate::StoreError;
use crate::StoreResult;
use crate::WakeEventId;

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
mod evidence;

pub use assignment::*;
pub use evidence::*;

pub const DEFAULT_OBSERVATION_LIMIT: usize = 20;
pub const MAX_OBSERVATION_LIMIT: usize = 100;
pub const MAX_WAKE_EVENTS_PER_ROOT: usize = 256;
pub const MAX_WAKE_EVENTS_PER_READ: usize = 50;
pub const DEFAULT_BINDING_LIMIT: usize = 100;
pub const MAX_BINDING_LIMIT: usize = 256;
pub const MAX_VALIDATION_CALLS_PER_TASK: usize = 100;
pub const DEFAULT_WORKSPACE_LEASE_SECONDS: i64 = 120;
pub const MAX_VALIDATION_LEASE_SECONDS: i64 = 120;
pub const NONPRODUCTIVE_RECOVERY_POLICY_VERSION: u32 = 1;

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

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum ObservationKind {
        Accepted => "accepted",
        Starting => "starting",
        Reading => "reading",
        Editing => "editing",
        Reviewing => "reviewing",
        Validating => "validating",
        Blocked => "blocked",
        ToolCall => "tool_call",
        Mutation => "mutation",
        GateChanged => "gate_changed",
        ReceiptSealed => "receipt_sealed",
        /// Provisional evidence publication, never a receipt or terminal outcome.
        PartialResult => "partial_result",
        /// Host-only terminal diagnostics; does not modify acceptance or sealed receipts.
        HostCompletion => "host_completion",
        Completed => "completed",
        NeedsMain => "needs_main",
        Violated => "violated",
        Abandoned => "abandoned",
    }
}

impl ObservationKind {
    #[doc(hidden)]
    pub fn is_meaningful_progress(self) -> bool {
        matches!(
            self,
            Self::Reading
                | Self::Editing
                | Self::Reviewing
                | Self::Validating
                | Self::Blocked
                | Self::ToolCall
                | Self::Mutation
                | Self::GateChanged
                | Self::ReceiptSealed
                | Self::PartialResult
                | Self::Completed
                | Self::NeedsMain
                | Self::Violated
                | Self::Abandoned
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeObservation {
    /// Host scheduling metadata, never an authored acceptance claim. Unknown
    /// future codes remain retrievable without inferring a successful result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_stop_cause: Option<String>,
    pub event_id: MutationEventId,
    pub wake_event_id: WakeEventId,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub kind: ObservationKind,
    pub summary: String,
    pub call_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

const PARENT_DELIVERY_SUFFIX: &str = ":parent-delivery";
pub(crate) const DELIVERY_RECOVERY_SUFFIXES: [&str; 2] = [PARENT_DELIVERY_SUFFIX, ":result-retention"];

pub fn parent_delivery_origin(turn_id: &str) -> String {
    format!("{turn_id}{PARENT_DELIVERY_SUFFIX}")
}

/// Delivery failures are not a newer execution terminal, including old retention keys.
pub fn delivery_recovery_turn(origin: &str) -> Option<&str> {
    DELIVERY_RECOVERY_SUFFIXES.iter().find_map(|suffix| origin.strip_suffix(*suffix))
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum AgentStatusClaim {
        Completed => "completed",
        NeedsMain => "needs_main",
        Blocked => "blocked",
        Failed => "failed",
        Violated => "violated",
        Abandoned => "abandoned",
    }
}

impl AgentStatusClaim {
    pub fn is_success(self) -> bool {
        self == Self::Completed
    }

    pub(crate) fn attempt_state(self) -> AttemptState {
        match self {
            Self::Completed => AttemptState::Completed,
            Self::Violated => AttemptState::Violated,
            Self::Abandoned => AttemptState::Abandoned,
            Self::NeedsMain | Self::Blocked | Self::Failed => AttemptState::NeedsMain,
        }
    }
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum CriterionStatus {
        Passed => "passed",
        Failed => "failed",
        NotRun => "not_run",
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CriterionResult {
    pub criterion_id: String,
    pub status: CriterionStatus,
    pub evidence: Option<String>,
    /// Narrative evidence remains readable, but does not establish execution proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<CriterionEvidenceRef>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeclaredChange {
    pub path: String,
    pub summary: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReceiptDraft {
    pub status: AgentStatusClaim,
    pub summary: String,
    pub criterion_results: Vec<CriterionResult>,
    pub declared_changes: Vec<DeclaredChange>,
    pub validation_call_ids: Vec<String>,
    pub blockers: Vec<String>,
    pub risks: Vec<String>,
    pub next_action: Option<String>,
    /// Host ledger, never model input: repository paths this attempt's own
    /// patches wrote. `None` when the host cannot vouch for a complete ledger.
    #[serde(skip)]
    pub host_written_paths: Option<Vec<String>>,
}

/// Host observation at review handoff, not semantic acceptance or a live lease.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReviewCheckpoint {
    Matched { sha256: String, entries: usize },
    Unavailable { reason: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentReceipt {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub status: AgentStatusClaim,
    /// Host admission provenance for a seal made under additive typed semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_amendment_contract: Option<bool>,
    pub summary: String,
    pub criterion_results: Vec<CriterionResult>,
    pub declared_changes: Vec<DeclaredChange>,
    pub validation_call_ids: Vec<String>,
    pub blockers: Vec<String>,
    pub risks: Vec<String>,
    pub next_action: Option<String>,
    #[serde(default)]
    pub evidence_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_source_manifest: Option<crate::SourceManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_checkpoint: Option<ReviewCheckpoint>,
    pub sealed_at: DateTime<Utc>,
}

impl AgentReceipt {
    /// The caller supplies its current attempt, not an exact historical lookup.
    pub fn supports_current_contract(&self, assignment: &Assignment, current: &Attempt) -> bool {
        self.assignment_id == assignment.assignment_id
            && current.assignment_id == self.assignment_id
            && current.attempt_id == self.attempt_id
            && current.sealed_at == Some(self.sealed_at)
            && !matches!(current.state, AttemptState::Abandoned | AttemptState::Violated)
            && !matches!(self.status, AgentStatusClaim::Abandoned | AgentStatusClaim::Violated)
            && (current.amendment.is_none() || self.preserved_amendment_contract == Some(true))
    }

    /// Check the immutable claim against the whole current typed contract.
    /// Consumers that require live-evidence applicability must verify that separately.
    pub fn completes_current_contract(&self, assignment: &Assignment, current: &Attempt) -> bool {
        if current.state != AttemptState::Completed
            || self.status != AgentStatusClaim::Completed
            || !self.blockers.is_empty()
            || !self.supports_current_contract(assignment, current)
        {
            return false;
        }
        let criteria = assignment.effective_criteria(current.amendment.as_ref());
        !criteria.is_empty()
            && self.criterion_results.len() == criteria.len()
            && criteria.iter().all(|criterion| {
                self.criterion_results.iter().any(|result| {
                    result.criterion_id == criterion.id && result.status == CriterionStatus::Passed
                })
            })
    }
}

/// Bounded result of evaluating the generic productivity deadline against owned operations.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProductivitySummary {
    pub active_owned_operation_count: u32,
    pub cancelled_expired_operation_count: u32,
    pub recovery_threshold_seconds: u64,
    pub recovery_policy_version: u32,
}

/// Atomic outcome of one nonproductive-assignment recovery evaluation.
#[doc(hidden)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NonproductiveRecovery {
    NotEligible,
    Suspended(ProductivitySummary),
    Recovered {
        receipt: Box<AgentReceipt>,
        productivity: ProductivitySummary,
    },
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
    pub enum GateKind {
        Risk => "risk",
        Review => "review",
        Verification => "verification",
        Mutation => "mutation",
        Ownership => "ownership",
    }
}

impl GateKind {
    pub(crate) const ATTEMPT_SCOPED: [Self; 2] = [Self::Review, Self::Verification];
    // The pending-gate fence follows waiver policy, not verdict lifetime.
    pub(crate) const WAIVABLE: [Self; 2] = [Self::Review, Self::Verification];

    pub fn is_waivable(self) -> bool {
        Self::WAIVABLE.contains(&self)
    }
}

impl std::fmt::Display for GateKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}",
            serde_json::to_value(self).unwrap_or_default()
        )
    }
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum GateStatus {
        Pending => "pending",
        Passed => "passed",
        ChangesRequested => "changes_requested",
        Failed => "failed",
        Waived => "waived",
        Violated => "violated",
    }
}

impl GateStatus {
    pub(crate) const REJECTED: [Self; 3] = [Self::Failed, Self::ChangesRequested, Self::Violated];

    pub fn is_sealed(self) -> bool {
        self != Self::Pending
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentGate {
    pub assignment_id: AssignmentId,
    pub kind: GateKind,
    pub status: GateStatus,
    pub reason: String,
    pub waiver_reason: Option<String>,
    #[serde(default)]
    pub evidence_epoch: u64,
    pub updated_at: DateTime<Utc>,
    pub sealed_at: Option<DateTime<Utc>>,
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskDomain {
    Concurrency,
    UnsafeCode,
    Lifecycle,
    Persistence,
    Schema,
    Protocol,
    Security,
    Installation,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RiskFacts {
    pub configured_high_risk_path: bool,
    pub cross_owner_scope: bool,
    pub domains: BTreeSet<RiskDomain>,
    pub non_generated_changed_files: u32,
    pub non_generated_changed_lines: u32,
    pub focused_validation_succeeded: bool,
    pub ownership_conflict: bool,
    pub drift: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RiskGateDecision {
    pub review_required: bool,
    pub reasons: Vec<String>,
}

pub const CONCURRENT_DRIFT_REASON: &str = "concurrent drift";

pub fn evaluate_risk_gate(facts: &RiskFacts) -> RiskGateDecision {
    let mut reasons = Vec::new();
    if facts.configured_high_risk_path {
        reasons.push("configured high-risk contract or path".to_string());
    }
    if facts.cross_owner_scope {
        reasons.push("cross-owner scope".to_string());
    }
    for domain in &facts.domains {
        let reason = match domain {
            RiskDomain::Concurrency => "concurrency risk",
            RiskDomain::UnsafeCode => "unsafe risk",
            RiskDomain::Lifecycle => "lifecycle risk",
            RiskDomain::Persistence => "persistence risk",
            RiskDomain::Schema => "schema risk",
            RiskDomain::Protocol => "protocol risk",
            RiskDomain::Security => "security risk",
            RiskDomain::Installation => "installation risk",
        };
        reasons.push(reason.to_string());
    }
    if facts.non_generated_changed_files > 5 {
        reasons.push("more than five non-generated changed files".to_string());
    }
    if facts.non_generated_changed_lines > 400 {
        reasons.push("more than 400 non-generated changed lines".to_string());
    }
    if !facts.focused_validation_succeeded {
        reasons.push("missing successful focused validation".to_string());
    }
    if facts.ownership_conflict {
        reasons.push("ownership conflict".to_string());
    }
    if facts.drift {
        reasons.push(CONCURRENT_DRIFT_REASON.to_string());
    }
    RiskGateDecision {
        review_required: !reasons.is_empty(),
        reasons,
    }
}

/// The exact successful prerequisite admitted with an assignment, not a claim
/// that it remains accepted or that its filesystem inputs remain current.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyAdmission {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub receipt_sha256: String,
    pub gates: Vec<AgentGate>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentTask {
    pub assignment: Assignment,
    /// Empty on legacy records whose admission provenance was not captured.
    #[serde(default)]
    pub dependency_admissions: Vec<DependencyAdmission>,
    /// Current durable prerequisite authority at this read, not filesystem freshness.
    #[serde(default)]
    pub dependency_blockers: Vec<DependencyBlocker>,
    pub current_attempt: Attempt,
    pub gates: Vec<AgentGate>,
    pub receipt: Option<AgentReceipt>,
    #[serde(default)]
    pub validation_calls: Vec<ValidationCall>,
    /// Derived at this read, not durable proof or a reusable freshness receipt.
    #[serde(default)]
    pub criterion_assessments: Vec<CriterionAssessment>,
    #[serde(default)]
    pub workspace_status: WorkspaceTaskStatus,
    pub observations: Vec<RuntimeObservation>,
}

impl AgentTask {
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
        if Self::criterion_requires_owner_evidence(criterion) {
            return self.criterion_has_applicable_evidence(id);
        }
        receipt.criterion_results.iter()
            .any(|result| result.criterion_id == id && result.status == CriterionStatus::Passed)
    }

    fn criterion_requires_owner_evidence(criterion: &AcceptanceCriterion) -> bool {
        criterion.evidence_policy.kind != CriterionEvidenceRequirement::ReportOnly
    }

    fn criterion_has_applicable_evidence(&self, id: &str) -> bool {
        self.criterion_assessments.iter()
            .any(|assessment| assessment.criterion_id == id && assessment.satisfied)
    }

    /// Covers the current receipt, live criterion assessments and prerequisite
    /// authority. Consumers still apply their own review/verification gates.
    pub fn current_contract_is_completed(&self) -> bool {
        self.dependency_blockers.is_empty()
            && self.receipt.as_ref().is_some_and(|receipt| {
                receipt.completes_current_contract(&self.assignment, &self.current_attempt)
                    && self.assignment.effective_criteria(self.current_attempt.amendment.as_ref())
                        .iter().all(|criterion| !Self::criterion_requires_owner_evidence(criterion)
                            || self.criterion_has_applicable_evidence(&criterion.id))
            })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTaskAuthorization {
    pub assignment: Assignment,
    pub repo_root: String,
    pub root_session_id: String,
    pub current_attempt: Attempt,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WakeEvent {
    pub event_id: WakeEventId,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub reason: ObservationKind,
    pub summary: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WakeRead {
    #[serde(default)]
    pub status: WakeReadStatus,
    pub reason: Option<ObservationKind>,
    pub updated_agents: Vec<WakeEvent>,
    pub latest_event_id: Option<WakeEventId>,
    /// Events that fell out of the retained wake stream before this read.
    #[serde(default)]
    pub lost_to_retention_count: u64,
    /// Retained events after `latest_event_id` that did not fit in this page.
    #[serde(default)]
    pub remaining_count: u64,
    pub truncated_count: u64,
    pub timed_out: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeReadStatus {
    /// Status was absent from a response serialized by an older producer.
    #[default]
    Unknown,
    NoStream,
    Empty,
    EventsAvailable,
    TimedOut,
    Closed,
}
