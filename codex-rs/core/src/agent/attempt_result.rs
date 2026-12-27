//! Owns the exact-attempt snapshot shown to a parent agent, and its one locator.

use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptId;
use codex_tools::builtin_specs::AgentAcceptance as Acceptance;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::agent::receipt_text::DISPLAYED_ITEMS;
use crate::agent::receipt_text::receipt_handoff;
use crate::session::turn_execution::WaitOwnerAdapter;

// Share one budget across the selected set, never a partial receipt.
pub(super) const INLINE_RECEIPT_BYTES: usize = 12 * 1024;

/// The same exact-attempt snapshot for agent_task/get and automatic handoff.
/// Neither path asserts current gate state or workspace freshness.
#[derive(Debug, serde::Deserialize, Serialize)]
pub(crate) struct AgentAttemptResult {
    attempt: Attempt,
    receipt: Option<AgentReceipt>,
    acceptance: Acceptance,
    // Only automatic delivery has an observed terminal event. Never change
    // the serialized, exact-attempt agent_task/get contract.
    #[serde(skip)]
    pub(crate) projected_from: Option<codex_protocol::protocol::AgentStatus>,
}

/// The one call that reads a stored task or, with `attempt_id`, an exact attempt and its
/// receipt. Waits, gate receipts, mail and refusals all name this locator.
pub(crate) fn stored_attempt_locator(assignment_id: AssignmentId, attempt_id: Option<AttemptId>) -> Value {
    let mut arguments = json!({"assignment_id": assignment_id});
    if let Some(attempt_id) = attempt_id {
        arguments["attempt_id"] = json!(attempt_id);
    }
    json!({
        "tool": "agent_task",
        "arguments": {"operation": "get", "arguments": arguments},
    })
}

/// The arguments of that locator as they are written in a call.
pub(crate) fn stored_attempt_arguments(assignment_id: AssignmentId, attempt_id: AttemptId) -> String {
    stored_attempt_locator(assignment_id, Some(attempt_id))["arguments"].to_string()
}

pub(super) fn receipt_matches_binding(receipt: &AgentReceipt, binding: &AgentTaskBinding) -> bool {
    receipt.assignment_id == binding.assignment_id && receipt.attempt_id == binding.attempt_id
}

impl AgentAttemptResult {
    pub(crate) fn new(attempt: Attempt, receipt: Option<AgentReceipt>) -> Self {
        Self { attempt, receipt, projected_from: None, acceptance: Acceptance::NotEvaluated }
    }

    pub(crate) fn is_generated_report(&self, status: &codex_protocol::protocol::AgentStatus) -> bool {
        use codex_protocol::protocol::AgentStatus;
        let message = match status {
            AgentStatus::Completed(Some(message)) => message,
            AgentStatus::CompletedWithSurface {
                last_agent_message: Some(message),
                surfaced_result,
            } if surfaced_result.adapter == WaitOwnerAdapter::AgentReceipt.as_str() => message,
            _ => return false,
        };
        self.receipt.as_ref().is_some_and(|receipt| receipt_handoff(receipt) == *message)
    }

    fn sealed_receipt(&self) -> Option<&AgentReceipt> {
        let receipt = self.receipt.as_ref()?;
        (self.attempt.assignment_id == receipt.assignment_id
            && self.attempt.attempt_id == receipt.attempt_id
            && self.attempt.sealed_at == Some(receipt.sealed_at))
            .then_some(receipt)
    }

    pub(crate) fn inline(&self, binding: &AgentTaskBinding) -> Option<String> {
        if !receipt_matches_binding(self.sealed_receipt()?, binding) {
            return None;
        }
        let mut bytes = vec![0; INLINE_RECEIPT_BYTES];
        let mut space = bytes.as_mut_slice();
        serde_json::to_writer(&mut space, self).ok()?;
        let used = INLINE_RECEIPT_BYTES - space.len();
        bytes.truncate(used);
        String::from_utf8(bytes).ok()
    }

    /// The bound verdict with the changed paths, so that it covers everything the receipt's
    /// own text says.
    pub(crate) fn bound_verdict(&self, binding: &AgentTaskBinding) -> Option<Value> {
        let receipt = self.sealed_receipt()?;
        if !receipt_matches_binding(receipt, binding) {
            return None;
        }
        let mut verdict = self.verdict()?;
        let changes = &receipt.declared_changes;
        if !changes.is_empty() {
            verdict["changed_paths"] = changes.iter().take(DISPLAYED_ITEMS)
                .map(|change| change.path.as_str()).collect();
            verdict["changed_path_count"] = changes.len().into();
        }
        Some(verdict)
    }

    /// A projection is never a receipt. Keep the verdict separate from the
    /// exact agent_task/get shape, including when the attempt was amended.
    pub(crate) fn verdict(&self) -> Option<Value> {
        let receipt = self.sealed_receipt()?;
        let criteria = receipt.criterion_results.iter().map(|row| json!({
            "criterion_id": row.criterion_id,
            "status": row.status,
            "evidence_kind": row.evidence_ref.as_ref().map(|citation| citation.kind),
            "has_narrative": row.evidence.is_some(),
        })).collect::<Vec<_>>();
        Some(json!({
            "state": self.attempt.state,
            "status": receipt.status,
            "sealed_at": receipt.sealed_at,
            "summary": receipt.summary,
            "criterion_results": criteria,
            "blockers": receipt.blockers,
            "risks": receipt.risks,
            "next_action": receipt.next_action,
        }))
    }
}
