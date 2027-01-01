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
    // Legacy receipts have counts only. Missing references are never fresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<ReportSource>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReportSource {
    uri: String,
    source_sha256: String,
    whole_file: bool,
    /// One-based inclusive line intervals, independent of source encoding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lines: Vec<(usize, usize)>,
}

impl ReportReads {
    /// Bound the locator list independently of the actual coverage obligation.
    /// All sources must pass reconciliation even when their locators do not fit.
    pub fn from_verified(
        files: impl IntoIterator<Item = (String, String, bool, Vec<(usize, usize)>)>,
    ) -> Self {
        const MAX_SOURCES: usize = 128;
        let mut remaining = 64 * 1024_usize - 2;
        let mut reads = Self::default();
        for (uri, source_sha256, whole_file, lines) in files {
            reads.files += 1;
            reads.whole_files += usize::from(whole_file);
            let source = ReportSource { uri, source_sha256, whole_file, lines };
            if reads.sources.len() < MAX_SOURCES
                && let Ok(bytes) = serde_json::to_vec(&source)
                && let Some(left) = remaining.checked_sub(bytes.len() + 1)
            {
                remaining = left;
                reads.sources.push(source);
            }
        }
        reads
    }

    pub fn sources(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.sources.iter().map(|source| (source.uri.as_str(), source.source_sha256.as_str()))
    }

    /// The same without the list, which can be larger than the rest of the receipt.
    pub fn counts(&self) -> Self {
        Self { files: self.files, whole_files: self.whole_files, ..Self::default() }
    }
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
    /// A root-selected quotation identifies an individual finding even in an
    /// older free-text receipt. It locates a claim, never a verdict on it.
    pub fn has_finding(&self, criterion_id: &str, finding: &str) -> bool {
        if finding.trim().is_empty() || finding.len() > 2048 {
            return false;
        }
        self.criterion_results.iter().find(|row| row.criterion_id == criterion_id)
            .and_then(|row| row.evidence.as_deref())
            .is_some_and(|text| text.find(finding).is_some_and(|start| text.rfind(finding) == Some(start)))
    }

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
