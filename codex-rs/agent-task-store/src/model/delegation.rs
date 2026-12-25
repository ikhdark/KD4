//! Adapt a single task-store observation. No worker-supplied narrative,
//! prior-attempt call or unbound receipt reference is an evidence policy.
use super::*;
use codex_verification::delegation::{DelegationCoverage, GateFact, ReceiptScope, Settlement};

pub(super) fn has_evidence(assessments: &[CriterionAssessment], id: &str) -> bool {
    assessments.iter().any(|row| row.criterion_id == id && row.satisfied)
}

/// Both callers first validate the exact relational seal and complete contract.
pub(crate) fn applicable_scope(
    assignment: &Assignment,
    attempt: &Attempt,
    assessments: &[CriterionAssessment],
) -> Option<ReceiptScope> {
    if assessments.iter().any(|assessment| !assessment.satisfied) {
        return None;
    }
    let mut scope = ReceiptScope { prior_attempts_excluded: attempt.ordinal, ..Default::default() };
    for criterion in assignment.effective_criteria(attempt.amendment.as_ref()).iter() {
        let policy = &criterion.evidence_policy;
        if policy.kind != CriterionEvidenceRequirement::ReportOnly
            && !has_evidence(assessments, &criterion.id)
        {
            return None;
        }
        scope.historical_only += usize::from(policy.freshness == EvidenceFreshness::Historical);
        match policy.kind {
            CriterionEvidenceRequirement::ReportOnly => scope.report_only += 1,
            CriterionEvidenceRequirement::SourceInspection => scope.source_acquisition += 1,
            CriterionEvidenceRequirement::ValidationExecution => {
                let argv = required_command_argv(policy.required_evidence.as_deref()?)?;
                let (program, args) = argv.split_first()?;
                if codex_verification::assurance::check_only(program, args) {
                    scope.check_only += 1;
                } else {
                    scope.execution_only += 1;
                }
            }
        }
    }
    Some(scope)
}

impl AgentTask {
    pub(super) fn receipt_settlement(&self) -> Settlement {
        let attempt = &self.current_attempt;
        if !attempt.state.is_terminal() {
            return Settlement::AwaitingReceipt;
        }
        if !self.receipt.as_ref().is_some_and(|receipt| {
            receipt.completes_current_contract(&self.assignment, attempt)
        }) {
            return Settlement::Ineligible;
        }
        if !self.dependency_blockers.is_empty() {
            return Settlement::Recheck;
        }
        applicable_scope(&self.assignment, attempt, &self.criterion_assessments)
            .map_or(Settlement::Recheck, Settlement::ReceiptOnly)
    }

    /// Task reads already demote unmatched attempt-scoped verdicts to pending.
    pub(crate) fn assess_delegation(&self) -> DelegationCoverage {
        let gates = self.gates.iter().map(|gate| match gate.status {
            GateStatus::Pending => GateFact::Pending,
            GateStatus::ChangesRequested | GateStatus::Failed | GateStatus::Violated => GateFact::Rejected,
            GateStatus::Waived => GateFact::Cleared,
            GateStatus::Passed if gate.assignment_id == self.assignment.assignment_id
                && gate.sealed_receipt_attempt_id == Some(self.current_attempt.attempt_id)
                && gate.sealed_at.is_some() => match gate.kind {
                    GateKind::Review => GateFact::ReceiptReviewPassed,
                    GateKind::Verification => GateFact::ReceiptVerificationPassed,
                    GateKind::Risk | GateKind::Ownership | GateKind::Mutation => GateFact::Cleared,
                },
            GateStatus::Passed => GateFact::Cleared,
        });
        DelegationCoverage::assess(self.receipt_settlement(), gates)
    }
}
