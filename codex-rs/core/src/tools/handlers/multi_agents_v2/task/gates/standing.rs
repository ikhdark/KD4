//! Owns what a gate receipt says about the attempt after the verdicts were recorded.

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;
use codex_otel::SessionTelemetry;
use codex_verification::delegation::Acceptance;
use codex_verification::delegation::Settlement;
use serde::Serialize;

use crate::agent::task_coordinator::AgentTaskCoordinator;

const NO_SEALED_RECEIPT: &str =
    "The worker has not sealed a receipt. This verdict does not attest to a receipt sealed later.";
const ROOT_OWNS_REMAINDER: &str = concat!(
    "The worker did not complete this attempt, and passed gates do not change that. ",
    "Finish or reassign the open work, then settle its plan row with your own evidence.",
);
const GATES_WITHOUT_VERDICT: &str = "The listed gates have no verdict on this attempt.";
const EVIDENCE_CHANGED: &str =
    "A criterion or prerequisite of the sealed receipt no longer holds. Read the task before relying on it.";
const NOT_ATTESTED: &str = concat!(
    "The verdicts do not attest to the sealed receipt: they were given before it was sealed, ",
    "waived, or rest on historical evidence.",
);

/// What is still open on the attempt, most limiting first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Remaining {
    SealedReceipt,
    RootDisposition,
    GateVerdicts,
    CurrentEvidence,
    Attestation,
    Nothing,
}

impl Remaining {
    fn of(task: &AgentTask, open_gates: &[GateKind], acceptance: Acceptance) -> Self {
        match task.current_attempt.state {
            AttemptState::Active => Self::SealedReceipt,
            AttemptState::NeedsMain | AttemptState::Violated | AttemptState::Abandoned => Self::RootDisposition,
            AttemptState::Completed => match task.delegation_coverage.map(|coverage| coverage.settlement) {
                _ if !open_gates.is_empty() => Self::GateVerdicts,
                Some(Settlement::ReceiptOnly(_)) if acceptance == Acceptance::RootGatesPassedOnly => Self::Nothing,
                Some(Settlement::ReceiptOnly(_)) => Self::Attestation,
                _ => Self::CurrentEvidence,
            },
        }
    }

    fn explanation(self) -> Option<&'static str> {
        match self {
            Self::SealedReceipt => Some(NO_SEALED_RECEIPT),
            Self::RootDisposition => Some(ROOT_OWNS_REMAINDER),
            Self::GateVerdicts => Some(GATES_WITHOUT_VERDICT),
            Self::CurrentEvidence => Some(EVIDENCE_CHANGED),
            Self::Attestation => Some(NOT_ATTESTED),
            Self::Nothing => None,
        }
    }
}

/// The effective state of one attempt. It reports the store's own assessment and never
/// turns a worker's hand-back into a completed attempt.
#[derive(Debug, Serialize)]
pub(super) struct AttemptStanding {
    attempt_id: AttemptId,
    state: AttemptState,
    receipt_sealed: bool,
    acceptance: Acceptance,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    gates_without_verdict: Vec<GateKind>,
    remaining: Remaining,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

impl AttemptStanding {
    pub(super) fn of(task: &AgentTask) -> Self {
        // A review or verification that nobody gave has no row at all.
        let gates_without_verdict = GateKind::ALL
            .iter()
            .copied()
            .filter(|kind| match task.gates.iter().find(|gate| gate.kind == *kind) {
                Some(gate) => gate.status == GateStatus::Pending,
                None => GateKind::ATTEMPT_SCOPED.contains(kind),
            })
            .collect::<Vec<_>>();
        let acceptance = task
            .delegation_coverage
            .map_or(Acceptance::Unproven, |coverage| coverage.acceptance);
        let remaining = Remaining::of(task, &gates_without_verdict, acceptance);
        Self {
            attempt_id: task.current_attempt.attempt_id,
            state: task.current_attempt.state,
            receipt_sealed: task.current_attempt.sealed_at.is_some() && task.receipt.is_some(),
            acceptance,
            gates_without_verdict,
            remaining,
            note: remaining.explanation(),
        }
    }

    /// Read the task once after its verdicts. A failed read leaves the recorded verdicts valid.
    pub(super) async fn read(
        coordinator: &AgentTaskCoordinator,
        assignment_id: AssignmentId,
        telemetry: &SessionTelemetry,
    ) -> Option<Self> {
        match coordinator.get_agent_task(assignment_id, Some(0)).await {
            Ok(task) => {
                coordinator.emit_terminal_metrics_from_snapshot(&task, telemetry);
                Some(Self::of(&task))
            }
            Err(error) => {
                tracing::warn!(target: super::super::LOG_TARGET, %assignment_id, %error, "gate standing unavailable");
                None
            }
        }
    }
}
