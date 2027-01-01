//! Owns the exact-attempt snapshot shown to a parent agent, and its one locator.

use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::SourceManifest;
use codex_tools::builtin_specs::AgentAcceptance as Acceptance;
use codex_verification::delegation::Settlement;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::agent::receipt_text::DISPLAYED_ITEMS;
use crate::agent::receipt_text::receipt_handoff;
use crate::session::turn_execution::WaitOwnerAdapter;

/// One attempt in a completion message, or everything a selected wait returns. Never a partial
/// receipt. Recorded receipts with long criterion evidence reach 23.4 KiB.
pub(super) const INLINE_RECEIPT_BYTES: usize = 24 * 1024;

/// Its own line, so that the attempt labels stay as compaction knows them.
pub(crate) const SOURCE_LISTS_OMITTED: &str =
    "Left out below: source_manifest, handoff_source_manifest and host_layouts, source evidence that only the host uses, and report_reads.sources, the file revisions behind the report's citations. The pinned agent_task/get has them and says which files changed since.";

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
    #[serde(skip)]
    pub(crate) source_lists_omitted: bool,
    // Advisory at delivery only, never part of the immutable seal.
    #[serde(skip)]
    settlement: Option<Settlement>,
}

/// The content hashes of the whole write scope and of every file that a report cites. They can be
/// larger than the result itself, so a copy for the model goes without them.
pub(super) struct SourceLists {
    handoff: Option<SourceManifest>,
    layouts: codex_agent_task_store::HostLayouts,
    reads: Option<codex_agent_task_store::ReportReads>,
}

impl SourceLists {
    pub(super) fn take(receipt: &mut AgentReceipt) -> Self {
        let counts = receipt.report_reads.as_ref().map(codex_agent_task_store::ReportReads::counts);
        Self {
            handoff: receipt.handoff_source_manifest.take(),
            layouts: std::mem::take(&mut receipt.host_layouts),
            reads: std::mem::replace(&mut receipt.report_reads, counts),
        }
    }

    fn is_empty(&self) -> bool {
        self.handoff.is_none() && self.reads.as_ref().is_none_or(|reads| reads.sources().len() == 0)
    }

    pub(super) fn restore(self, receipt: &mut AgentReceipt) {
        receipt.handoff_source_manifest = self.handoff;
        receipt.host_layouts = self.layouts;
        receipt.report_reads = self.reads;
    }
}

/// For a lookup that keeps the file revisions behind the citations.
const HOST_EVIDENCE_OMITTED: &str =
    "Left out below: source_manifest, handoff_source_manifest and host_layouts, source evidence that only the host uses. The pinned agent_task/get has them.";

/// Takes the hashes that a correction started from out of a copy for the model.
fn take_correction_baseline(attempt: &mut Attempt) -> Option<SourceManifest> {
    attempt.amendment.as_mut()?.source_manifest.take()
}

/// Takes all of this host evidence out of a copy for the model. Returns the notice to show with
/// the copy when something was left out.
pub(crate) fn omit_host_evidence(
    attempt: &mut Attempt,
    receipt: Option<&mut AgentReceipt>,
) -> Option<&'static str> {
    let baseline = take_correction_baseline(attempt);
    // The file list behind the citations stays: this lookup reports freshness in its order.
    let in_receipt = receipt.is_some_and(|receipt| {
        let (handoff, layouts) = (receipt.handoff_source_manifest.take(), std::mem::take(&mut receipt.host_layouts));
        handoff.is_some() || !layouts.is_empty()
    });
    (baseline.is_some() || in_receipt).then_some(HOST_EVIDENCE_OMITTED)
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
        Self {
            attempt, receipt, projected_from: None, source_lists_omitted: false,
            acceptance: Acceptance::NotEvaluated,
            settlement: None,
        }
    }

    /// The snapshot for automatic delivery, without the source lists.
    pub(crate) fn delivered(
        task: AgentTask,
        projected_from: Option<codex_protocol::protocol::AgentStatus>,
    ) -> Self {
        let mut attempt = task.current_attempt;
        let mut receipt = task.receipt;
        let baseline = take_correction_baseline(&mut attempt);
        let lists = receipt.as_mut().map(SourceLists::take);
        Self {
            projected_from,
            settlement: task.delegation_coverage.map(|coverage| coverage.settlement),
            source_lists_omitted: baseline.is_some() || lists.is_some_and(|lists| !lists.is_empty()),
            ..Self::new(attempt, receipt)
        }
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

    /// Whether the receipt's summary already ends with all of the status's text, as it does when
    /// the host seals for a worker that submitted nothing. A typed surface is more than its text.
    pub(crate) fn receipt_quotes(&self, status: &codex_protocol::protocol::AgentStatus) -> bool {
        use codex_protocol::protocol::AgentStatus;
        let (AgentStatus::Completed(Some(text)) | AgentStatus::Errored(text)) = status else {
            return false;
        };
        !text.trim().is_empty()
            && self.receipt.as_ref().is_some_and(|receipt| receipt.summary.ends_with(text.as_str()))
    }

    fn sealed_receipt(&self) -> Option<&AgentReceipt> {
        let receipt = self.receipt.as_ref()?;
        (self.attempt.assignment_id == receipt.assignment_id
            && self.attempt.attempt_id == receipt.attempt_id
            && self.attempt.sealed_at == Some(receipt.sealed_at))
            .then_some(receipt)
    }

    fn bound_receipt(&self, binding: &AgentTaskBinding) -> Option<&AgentReceipt> {
        let receipt = self.sealed_receipt()?;
        receipt_matches_binding(receipt, binding).then_some(receipt)
    }

    pub(crate) fn bound_settlement(&self, binding: &AgentTaskBinding) -> Option<Settlement> {
        self.bound_receipt(binding)?;
        self.settlement
    }

    pub(crate) fn inline(&self, binding: &AgentTaskBinding) -> Option<String> {
        self.bound_receipt(binding)?;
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
        let receipt = self.bound_receipt(binding)?;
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
            "cites_source_inspection": row.evidence_ref.is_some(),
            "has_narrative": row.evidence.is_some(),
        })).collect::<Vec<_>>();
        Some(json!({
            "state": self.attempt.state,
            "status": receipt.status,
            "sealed_at": receipt.sealed_at,
            "summary": receipt.summary,
            "report_reads": receipt.report_reads.as_ref().map(codex_agent_task_store::ReportReads::counts),
            "criterion_results": criteria,
            "blockers": receipt.blockers,
            "risks": receipt.risks,
            "next_action": receipt.next_action,
        }))
    }
}
