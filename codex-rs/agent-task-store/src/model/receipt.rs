//! Owns the worker receipt with the contract it claims to complete.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use super::Attempt;
use super::AttemptState;
use super::assignment::*;
use super::evidence::*;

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

/// Distinct current files behind the assignment's exact inputs and reported line citations.
/// This measures acquisition at handoff, not review, execution or correctness.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReportReads {
    pub files: usize,
    pub whole_files: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReceiptDraft {
    #[serde(skip)]
    pub report_reads: Option<ReportReads>,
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
    /// Populated only from the bound worker's tracker, never from receipt arguments.
    #[serde(skip)]
    pub host_layouts: HostLayouts,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_reads: Option<ReportReads>,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub status: AgentStatusClaim,
    pub summary: String,
    pub criterion_results: Vec<CriterionResult>,
    pub declared_changes: Vec<DeclaredChange>,
    pub validation_call_ids: Vec<String>,
    pub blockers: Vec<String>,
    pub risks: Vec<String>,
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_source_manifest: Option<crate::SourceManifest>,
    #[serde(default, skip_serializing_if = "HostLayouts::is_empty")]
    pub host_layouts: HostLayouts,
    pub sealed_at: DateTime<Utc>,
}

pub type HostLayouts = std::collections::BTreeMap<String, codex_verification::runs::Layout>;

impl ReceiptDraft {
    /// A pure source_inspection contract already has its own stronger proof.
    pub fn needs_report_reads(&self, assignment: &Assignment, amendment: Option<&AttemptAmendment>) -> bool {
        self.status == AgentStatusClaim::Completed && assignment.write_scope.is_empty()
            && assignment.effective_criteria(amendment).iter()
                .any(|row| row.evidence_policy.kind == CriterionEvidenceRequirement::ReportOnly)
    }
}

impl AgentReceipt {
    /// The caller supplies the current attempt of the assignment.
    pub fn supports_current_contract(&self, assignment: &Assignment, current: &Attempt) -> bool {
        self.assignment_id == assignment.assignment_id
            && current.assignment_id == self.assignment_id
            && current.attempt_id == self.attempt_id
            && current.sealed_at == Some(self.sealed_at)
            && !matches!(current.state, AttemptState::Abandoned | AttemptState::Violated)
            && !matches!(self.status, AgentStatusClaim::Abandoned | AgentStatusClaim::Violated)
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
