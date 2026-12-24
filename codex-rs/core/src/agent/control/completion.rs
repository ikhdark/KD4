//! Selected-child completion waits over the lifecycle owner's durable stream.
//! No tasks are spawned: dropping the future unregisters the existing store
//! subscription. Capture the stream position before checking exact attempts,
//! then recheck only selected attempts named by committed events (or retention
//! loss). A follow-up cannot overwrite the terminal result being awaited.

use super::AgentControl;
use crate::agent::status::append_receipt_list;
use crate::agent::status::append_receipt_next_action;
use crate::session::turn_execution::WaitOwnerAdapter;
use crate::tools::context::encoded_size_at_most;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::timing::observations;
pub(crate) use codex_tools::builtin_specs::AgentAcceptance as Acceptance;
pub(crate) use codex_tools::builtin_specs::ChildCompletionReason as CompletionReason;
pub(crate) use codex_tools::builtin_specs::CompletionMode;
use codex_turn_timing::CausalAgentKind;
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::collections::HashSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const ATTEMPT_READS_IN_FLIGHT: usize = 8;
const ATTEMPT_READS_BUFFERED: usize = 64;
// Share one budget across the selected set, never a partial receipt.
const INLINE_RECEIPT_BYTES: usize = 12 * 1024;

/// The parent-facing result of a sealed receipt. The receipt is the hand-off:
/// every audited worker spent one more request only restating it in prose.
pub(crate) fn receipt_handoff(receipt: &AgentReceipt) -> String {
    let mut text = format!(
        "Receipt sealed with status {}. {}",
        receipt.status.as_str(),
        receipt.summary.trim()
    );
    let open = receipt
        .criterion_results
        .iter()
        .filter(|result| result.status != CriterionStatus::Passed)
        .map(|result| format!("{} {}", result.criterion_id, result.status.as_str()))
        .collect::<Vec<_>>();
    append_receipt_list(&mut text, "\nCriteria not passed: ", open.iter().map(String::as_str));
    append_receipt_list(
        &mut text,
        "\nChanged: ",
        receipt.declared_changes.iter().map(|change| change.path.as_str()),
    );
    append_receipt_list(&mut text, "\nBlockers: ", receipt.blockers.iter().map(String::as_str));
    append_receipt_list(&mut text, "\nRisks: ", receipt.risks.iter().map(String::as_str));
    append_receipt_next_action(&mut text, receipt.next_action.as_deref());
    text
}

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

fn receipt_matches_binding(receipt: &AgentReceipt, binding: &AgentTaskBinding) -> bool {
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

    pub(crate) fn bound_verdict(&self, binding: &AgentTaskBinding) -> Option<Value> {
        if !receipt_matches_binding(self.sealed_receipt()?, binding) {
            return None;
        }
        self.verdict()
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

pub(crate) const COMPLETE_ATTEMPT: &str =
    "Complete sealed attempt (agent_task/get snapshot; not acceptance). Reuse without refetching:";
pub(crate) const PARTIAL_ATTEMPT: &str =
    "Partial attempt; not acceptance. Use the pinned agent_task/get for the complete seal.";

// Keep the validated thread identity alongside the original durable binding.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(transparent)]
struct SelectedChild {
    #[serde(skip)]
    thread_id: ThreadId,
    binding: AgentTaskBinding,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ChildOutcome {
    task_name: String,
    thread_id: ThreadId,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    state: AttemptState,
    receipt_status: Option<AgentStatusClaim>,
    receipt_available: bool,
    result_recovery: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<Box<AgentReceipt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_batch_recovery: Option<Value>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Obligations {
    Pending(Vec<SelectedChild>),
    UnresolvedTargets(Vec<String>),
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ChildCompletionWait {
    pub(crate) reason: CompletionReason,
    mode: CompletionMode,
    outcomes: Vec<ChildOutcome>,
    #[serde(flatten)]
    obligations: Obligations,
    // A sealed producer receipt is not an integration/review verdict.
    acceptance: Acceptance,
}

impl ChildCompletionWait {
    pub(crate) fn unopened(reason: CompletionReason, mode: CompletionMode, targets: &[String]) -> Self {
        Self {
            reason,
            mode,
            outcomes: Vec::new(),
            obligations: Obligations::UnresolvedTargets(targets.to_vec()),
            acceptance: Acceptance::NotEvaluated,
        }
    }

    pub(crate) fn terminal_attempts(&self) -> HashMap<AssignmentId, AttemptId> {
        self.outcomes.iter().map(|row| (row.assignment_id, row.attempt_id)).collect()
    }

    pub(crate) fn receiver_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        let pending = match &self.obligations {
            Obligations::Pending(children) => children.as_slice(),
            Obligations::UnresolvedTargets(_) => &[],
        };
        self.outcomes.iter().map(|row| row.thread_id)
            .chain(pending.iter().map(|child| child.thread_id))
    }

    pub(crate) fn attach_batch_recovery(&mut self, recovery: Value) -> bool {
        let Some(first) = self.outcomes.iter_mut().find(|row| row.receipt_available && row.receipt.is_none()) else {
            return false;
        };
        first.receipt_batch_recovery = Some(recovery);
        true
    }
}

impl AgentControl {
    pub(crate) async fn wait_for_child_completions(
        &self,
        caller: &AgentPath,
        children: &[ThreadId],
        mode: CompletionMode,
        cancellation: &CancellationToken,
        deadline: Option<Instant>,
        mut on_omitted_receipt: impl FnMut(codex_agent_task_store::AgentReceipt),
    ) -> StoreResult<ChildCompletionWait> {
        let coordinator = self.task_coordinator();
        let root = coordinator.root_session_id().ok_or_else(|| {
            StoreError::InvalidAssignment(
                "completion wait requires durable task coordination".into(),
            )
        })?;
        let store = coordinator.store().ok_or_else(|| {
            StoreError::InvalidAssignment("completion wait task store is unavailable".into())
        })?;
        let mut bindings = HashMap::with_capacity(children.len());
        for (thread_id, binding) in coordinator.bindings_for_threads(children) {
            if binding.root_session_id == root
                && super::is_strict_descendant(&binding.agent_path, caller.as_str())
            {
                bindings.entry(thread_id).or_insert(SelectedChild { thread_id, binding });
            }
        }
        let mut seen = HashSet::with_capacity(bindings.len());
        let mut pending = children
            .iter()
            .filter(|child| seen.insert(**child))
            .map(|child| {
                // Preserve the caller's order for Any and result envelopes.
                bindings.remove(child).ok_or_else(|| {
                    StoreError::InvalidAssignment(format!(
                        "completion target {child} is not a bound descendant of {caller}"
                    ))
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        if pending.is_empty() {
            return Err(StoreError::InvalidAssignment(
                "completion targets cannot be empty".into(),
            ));
        }
        let mut outcomes = Vec::new();
        let mut receipt_budget = INLINE_RECEIPT_BYTES;
        let mut completed = vec![false; pending.len()];
        let mut remaining = completed.len();
        let work = async {
            // Snapshot before state inspection: events committed during inspection
            // are replayed by wait_for_wake_events, including before registration.
            let mut cursor = store.current_wake_cursor(&root).await?;
            let mut changed = pending
                .iter()
                .map(|child| child.binding.assignment_id)
                .collect::<HashSet<_>>();
            loop {
                // Read independent exact attempts concurrently, but consume
                // them in target order. Dropping the stream cancels only these
                // read futures and preserves every outcome already published.
                let mut reads = pending.iter().enumerate().map(|(i, child)| (i, &child.binding));
                // A finished read behind a slower earlier target is parked in
                // `arrived` instead of holding one of the read slots, so later
                // reads keep starting. Parked plus running reads stay bounded,
                // and results still leave strictly in target order.
                let mut started = 0_usize;
                let mut in_flight = futures::stream::FuturesUnordered::new();
                let mut arrived = std::collections::BTreeMap::new();
                let mut next = 0_usize;
                loop {
                    while in_flight.len() < ATTEMPT_READS_IN_FLIGHT
                        && in_flight.len() + arrived.len() < ATTEMPT_READS_BUFFERED
                    {
                        let Some((index, binding)) = reads.find(|(index, binding)| {
                            !completed[*index] && changed.contains(&binding.assignment_id)
                        }) else {
                            break;
                        };
                        let position = started;
                        started += 1;
                        let (assignment, attempt) = (binding.assignment_id, binding.attempt_id);
                        let store = &store;
                        in_flight.push(async move {
                            let read = store
                                .get_agent_attempt(assignment, attempt)
                                .await
                                .map(|(attempt, receipt)| (index, attempt, receipt));
                            (position, read)
                        });
                    }
                    let Some(read) = arrived.remove(&next) else {
                        // Reads start in order, so with nothing running the
                        // next position has no parked successor either.
                        let Some((position, read)) = in_flight.next().await else {
                            break;
                        };
                        arrived.insert(position, read);
                        continue;
                    };
                    next += 1;
                    let (index, attempt, receipt) = read?;
                    let SelectedChild { thread_id, binding } = &pending[index];
                    let receipt = receipt.filter(|receipt| receipt_matches_binding(receipt, binding));
                    let join_state = match attempt.state {
                        AttemptState::Active => continue,
                        AttemptState::Completed => observations::AgentJoinState::Completed,
                        AttemptState::NeedsMain => observations::AgentJoinState::NeedsMain,
                        AttemptState::Violated => observations::AgentJoinState::Violated,
                        AttemptState::Abandoned => observations::AgentJoinState::Abandoned,
                    };
                    if let Some(child) = binding.thread_id.as_deref()
                        && let Some(timing) = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
                        && let Some(turn) = timing.turn_timing_state()
                    {
                        let execution = &timing.execution_id().0;
                        turn.record_causal_agent(
                            CausalAgentKind::Join.as_str(),
                            child,
                            execution,
                            turn.monotonic_offset_ms(),
                        );
                        if observations::terminal_enabled() {
                            turn.observe_agent_joined(
                                execution,
                                observations::AgentJoinObservation {
                                    child_thread_id: *thread_id,
                                    assignment_id: binding.assignment_id.as_uuid(),
                                    attempt_id: binding.attempt_id.as_uuid(),
                                    state: join_state,
                                    receipt_available: receipt.is_some(),
                                },
                            );
                        }
                    }
                    let receipt_status = receipt.as_ref().map(|receipt| receipt.status);
                    // Charge only whole escaped receipts. An oversized receipt
                    // leaves space for later targets and keeps exact recovery.
                    let inline = receipt.and_then(|receipt| {
                        if let Some(bytes) = encoded_size_at_most(&receipt, receipt_budget) {
                            receipt_budget -= bytes;
                            Some(Box::new(receipt))
                        } else {
                            if !matches!(mode, CompletionMode::Any) && pending.len() > 1 {
                                on_omitted_receipt(receipt);
                            }
                            None
                        }
                    });
                    outcomes.push(ChildOutcome {
                        task_name: binding.agent_path.clone(),
                        thread_id: *thread_id,
                        assignment_id: binding.assignment_id,
                        attempt_id: binding.attempt_id,
                        state: attempt.state,
                        receipt_status,
                        receipt_available: receipt_status.is_some(),
                        result_recovery: json!({"tool": "agent_task", "arguments": {
                            "operation": "get",
                            "arguments": {
                                "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id
                            }
                        }}),
                        receipt: inline,
                        receipt_batch_recovery: None,
                    });
                    // No await separates publication from resolving this
                    // pending obligation. Partition once when the wait ends.
                    completed[index] = true;
                    remaining -= 1;
                    if matches!(mode, CompletionMode::Any) {
                        return Ok::<(), StoreError>(());
                    }
                }
                // Ready drains this scan without waiting for a second wake.
                // Any already returned at the first terminal attempt.
                if remaining == 0
                    || matches!(mode, CompletionMode::Ready) && !outcomes.is_empty()
                {
                    return Ok::<(), StoreError>(());
                }
                let wake = store.wait_for_wake_events(root.clone(), cursor).await?;
                cursor = wake.latest_event_id;
                changed = if wake.lost_to_retention_count > 0 {
                    pending
                        .iter()
                        .zip(&completed)
                        .filter_map(|(child, done)| (!*done).then_some(child.binding.assignment_id))
                        .collect()
                } else {
                    wake.updated_agents
                        .iter()
                        .map(|event| event.assignment_id)
                        .collect()
                };
            }
        };
        let timeout = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let reason = tokio::select! {
            biased;
            _ = cancellation.cancelled() => CompletionReason::Cancelled,
            _ = timeout => CompletionReason::TimedOut,
            outcome = work => {
                outcome?;
                CompletionReason::Completed
            }
        };
        let mut completed = completed.into_iter();
        pending.retain(|_| !completed.next().unwrap_or_else(|| unreachable!("one state per selected binding")));
        Ok(ChildCompletionWait {
            reason,
            mode,
            outcomes,
            obligations: Obligations::Pending(pending),
            acceptance: Acceptance::NotEvaluated,
        })
    }
}
