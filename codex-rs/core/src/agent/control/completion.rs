//! Selected-child completion waits over the lifecycle owner's durable stream.
//! No tasks are spawned: dropping the future unregisters the existing store
//! subscription. Capture the stream position before checking exact attempts,
//! then recheck only selected attempts named by committed events (or retention
//! loss). A follow-up cannot overwrite the terminal result being awaited.

use super::AgentControl;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::timing::observations;
use futures::StreamExt;
use serde::Deserialize;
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

/// The same exact-attempt snapshot for agent_task/get and automatic handoff.
/// Neither path asserts current gate state or workspace freshness.
#[derive(Debug, Serialize)]
pub(crate) struct AgentAttemptResult {
    attempt: Attempt,
    receipt: Option<AgentReceipt>,
    acceptance: &'static str,
}

impl AgentAttemptResult {
    pub(crate) fn new(attempt: Attempt, receipt: Option<AgentReceipt>) -> Self {
        Self { attempt, receipt, acceptance: "not_evaluated" }
    }

    pub(crate) fn inline(&self, binding: &AgentTaskBinding) -> Option<String> {
        let receipt = self.receipt.as_ref()?;
        if self.attempt.assignment_id != binding.assignment_id
            || self.attempt.attempt_id != binding.attempt_id
            || receipt.assignment_id != binding.assignment_id
            || receipt.attempt_id != binding.attempt_id
            || self.attempt.sealed_at != Some(receipt.sealed_at)
        {
            return None;
        }
        let mut bytes = vec![0; INLINE_RECEIPT_BYTES];
        let mut space = bytes.as_mut_slice();
        serde_json::to_writer(&mut space, self).ok()?;
        let used = INLINE_RECEIPT_BYTES - space.len();
        bytes.truncate(used);
        String::from_utf8(bytes).ok()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CompletionMode {
    #[default]
    Any,
    Ready,
    All,
}

#[derive(Debug, Serialize)]
pub(crate) struct ChildCompletionWait {
    pub(crate) reason: &'static str,
    mode: CompletionMode,
    outcomes: Vec<Value>,
    pending: Vec<AgentTaskBinding>,
    // A sealed producer receipt is not an integration/review verdict.
    acceptance: &'static str,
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
        let prefix = format!("{caller}/");
        let selected = children.iter().copied().collect::<HashSet<_>>();
        let mut bindings = HashMap::with_capacity(selected.len());
        for binding in coordinator.bindings_for_threads(&selected) {
            if binding.root_session_id == root
                && binding.agent_path.starts_with(&prefix)
                && let Some(id) = binding.thread_id.as_deref().and_then(|id| ThreadId::try_from(id).ok())
            {
                bindings.entry(id).or_insert(binding);
            }
        }
        let mut seen = HashSet::with_capacity(selected.len());
        let pending = children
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
        let mut result = ChildCompletionWait {
            reason: "completed",
            mode,
            outcomes: Vec::new(),
            pending,
            acceptance: "not_evaluated",
        };
        // The exact-attempt read already supplies the sealed receipt. Bound
        // serialization before allocating a JSON value for a large handoff.
        let mut receipt_bytes = vec![0_u8; INLINE_RECEIPT_BYTES];
        let mut receipt_budget = INLINE_RECEIPT_BYTES;
        let mut completed = vec![false; result.pending.len()];
        let mut remaining = completed.len();
        let work = async {
            // Snapshot before state inspection: events committed during inspection
            // are replayed by wait_for_wake_events, including before registration.
            let mut cursor = store.current_wake_cursor(&root).await?;
            let mut changed = result
                .pending
                .iter()
                .map(|binding| binding.assignment_id)
                .collect::<HashSet<_>>();
            loop {
                // Read independent exact attempts concurrently, but consume
                // them in target order. Dropping the stream cancels only these
                // read futures and preserves every outcome already published.
                let mut reads = result.pending.iter().enumerate();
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
                    let binding = &result.pending[index];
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
                        turn.record_causal_agent("join", child, execution, turn.monotonic_offset_ms());
                        if observations::terminal_enabled()
                            && let Ok(child_thread_id) = ThreadId::try_from(child)
                        {
                            turn.observe_agent_joined(
                                execution,
                                observations::AgentJoinObservation {
                                    child_thread_id,
                                    assignment_id: binding.assignment_id.as_uuid(),
                                    attempt_id: binding.attempt_id.as_uuid(),
                                    state: join_state,
                                    receipt_available: receipt.is_some(),
                                },
                            );
                        }
                    }
                    let mut outcome = json!({
                        "task_name": binding.agent_path, "thread_id": binding.thread_id,
                        "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id,
                        "state": attempt.state, "receipt_status": receipt.as_ref().map(|receipt| receipt.status),
                        "receipt_available": receipt.is_some(),
                        "result_recovery": {"tool": "agent_task", "arguments": {
                            "operation": "get",
                            "arguments": {
                                "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id
                            }
                        }}
                    });
                    // Keep exact recovery even when all evidence fits. The
                    // producer's claims are not current acceptance or proof.
                    if let Some(receipt) = receipt.as_ref()
                        && receipt.assignment_id == binding.assignment_id
                        && receipt.attempt_id == binding.attempt_id
                        && receipt_budget > 0
                    {
                        let mut space = &mut receipt_bytes[..receipt_budget];
                        if serde_json::to_writer(&mut space, receipt).is_ok() {
                            let remaining = space.len();
                            if let Ok(value) = serde_json::from_slice::<Value>(
                                &receipt_bytes[..receipt_budget - remaining],
                            ) {
                                outcome["receipt"] = value;
                                receipt_budget = remaining;
                            }
                        }
                    }
                    // Keep the same inline budget and exact per-attempt fallback. Allow
                    // the waiting handler to retain overflow from this read as a batch.
                    if !matches!(mode, CompletionMode::Any)
                        && result.pending.len() > 1
                        && outcome.get("receipt").is_none()
                        && let Some(receipt) = receipt
                        && receipt.assignment_id == binding.assignment_id
                        && receipt.attempt_id == binding.attempt_id
                    {
                        on_omitted_receipt(receipt);
                    }
                    result.outcomes.push(outcome);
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
                    || matches!(mode, CompletionMode::Ready) && !result.outcomes.is_empty()
                {
                    return Ok::<(), StoreError>(());
                }
                let wake = store.wait_for_wake_events(root.clone(), cursor).await?;
                cursor = wake.latest_event_id;
                changed = if wake.lost_to_retention_count > 0 {
                    result
                        .pending
                        .iter()
                        .zip(&completed)
                        .filter_map(|(binding, done)| (!*done).then_some(binding.assignment_id))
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
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => result.reason = "cancelled",
            _ = timeout => result.reason = "timed_out",
            outcome = work => outcome?,
        }
        let mut completed = completed.into_iter();
        result
            .pending
            .retain(|_| !completed.next().unwrap_or_else(|| unreachable!("one state per selected binding")));
        Ok(result)
    }
}
