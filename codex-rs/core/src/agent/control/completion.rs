//! Selected-child completion waits over the lifecycle owner's durable stream.
//! No tasks are spawned: dropping the future unregisters the existing store
//! subscription. Capture the stream position before checking exact attempts,
//! then recheck only selected attempts named by committed events (or retention
//! loss). A follow-up cannot overwrite the terminal result being awaited.

use super::AgentControl;
use crate::tools::context::encoded_size_at_most;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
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
use futures::TryStreamExt;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::collections::HashSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use crate::agent::attempt_result::INLINE_RECEIPT_BYTES;
use crate::agent::attempt_result::receipt_matches_binding;
use crate::agent::attempt_result::stored_attempt_locator;
use crate::agent::attempt_result::take_host_manifest;

const ATTEMPT_READS_IN_FLIGHT: usize = 8;
const ATTEMPT_READS_BUFFERED: usize = 64;

pub(crate) const COMPLETE_ATTEMPT: &str =
    "Complete sealed attempt (agent_task/get snapshot; not acceptance). Reuse without refetching:";
pub(crate) const PARTIAL_ATTEMPT: &str =
    "Partial attempt; not acceptance. Use the pinned agent_task/get for the complete seal.";

/// The remaining exact producer attempts, in subscription order. The binding
/// for each assignment is reauthorized on use; this is not a grant of access.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedContinuation {
    pub(crate) mode: CompletionMode,
    pub(crate) pending: Vec<SelectedAttempt>,
}

impl SelectedContinuation {
    pub(crate) fn threads(&self) -> Vec<ThreadId> {
        self.pending.iter().map(|attempt| attempt.thread_id).collect()
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedAttempt {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    thread_id: ThreadId,
}

pub(crate) enum ChildCompletionSelection<'a> {
    Threads { children: &'a [ThreadId], targets: &'a [String], mode: CompletionMode },
    Resume(&'a SelectedContinuation),
}

// Keep the validated thread identity alongside the durable binding.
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    delivered_as_message: bool,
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
    obligations: Option<Obligations>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) continuation: Option<SelectedContinuation>,
    // A sealed producer receipt is not an integration/review verdict.
    acceptance: Acceptance,
}

impl ChildCompletionWait {
    pub(crate) fn unopened(reason: CompletionReason, mode: CompletionMode, targets: &[String]) -> Self {
        Self {
            reason,
            mode,
            outcomes: Vec::new(),
            obligations: Some(Obligations::UnresolvedTargets(targets.to_vec())),
            continuation: None,
            acceptance: Acceptance::NotEvaluated,
        }
    }

    pub(crate) fn unopened_resume(reason: CompletionReason, continuation: &SelectedContinuation) -> Self {
        Self {
            reason,
            mode: continuation.mode,
            outcomes: Vec::new(),
            obligations: None,
            continuation: Some(continuation.clone()),
            acceptance: Acceptance::NotEvaluated,
        }
    }

    pub(crate) fn terminal_attempts(&self) -> HashMap<AssignmentId, AttemptId> {
        self.outcomes.iter().map(|row| (row.assignment_id, row.attempt_id)).collect()
    }

    pub(crate) fn receiver_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        let pending = match &self.obligations {
            Some(Obligations::Pending(children)) => children.as_slice(),
            Some(Obligations::UnresolvedTargets(_)) | None => &[],
        };
        self.outcomes.iter().map(|row| row.thread_id)
            .chain(pending.iter().map(|child| child.thread_id))
    }

    /// See `fit_receipts`.
    pub(crate) fn fit_receipts(&mut self, in_messages: &HashSet<AttemptId>) -> Vec<AgentReceipt> {
        fit_receipts(&mut self.outcomes, in_messages)
    }

    pub(crate) fn attach_batch_recovery(&mut self, recovery: Value) -> bool {
        let Some(first) = self.outcomes.iter_mut().find(|row| {
            row.receipt_available && !row.delivered_as_message && row.receipt.is_none()
        }) else {
            return false;
        };
        first.receipt_batch_recovery = Some(recovery);
        true
    }
}

/// Leaves out every receipt that a message carries, and the host's file hashes from the others.
/// Keeps those whole while they fit one result; an oversized one leaves its space to later
/// outcomes. Returns the exact receipts that did not fit.
fn fit_receipts(outcomes: &mut [ChildOutcome], in_messages: &HashSet<AttemptId>) -> Vec<AgentReceipt> {
    let mut budget = INLINE_RECEIPT_BYTES;
    let mut omitted = Vec::new();
    for outcome in outcomes {
        let Some(mut receipt) = outcome.receipt.take() else { continue };
        outcome.delivered_as_message = in_messages.contains(&outcome.attempt_id);
        if outcome.delivered_as_message {
            continue;
        }
        let manifest = take_host_manifest(&mut receipt);
        if let Some(bytes) = encoded_size_at_most(&receipt, budget) {
            budget -= bytes;
            outcome.receipt = Some(receipt);
        } else {
            (receipt.handoff_source_manifest, receipt.host_layouts) = manifest;
            omitted.push(*receipt);
        }
    }
    omitted
}

pub(crate) struct SelectedWaitError {
    pub(crate) error: StoreError,
    pub(crate) partial_completion: Option<Value>,
}

impl From<StoreError> for SelectedWaitError {
    fn from(error: StoreError) -> Self {
        Self { error, partial_completion: None }
    }
}

impl AgentControl {
    /// The outcomes hold exact receipts of any size; `fit_receipts` shapes them for the caller.
    pub(crate) async fn wait_for_child_completions(
        &self,
        caller: &AgentPath,
        selection: ChildCompletionSelection<'_>,
        cancellation: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<ChildCompletionWait, SelectedWaitError> {
        let coordinator = self.task_coordinator();
        let root = coordinator.root_session_id().ok_or_else(|| {
            StoreError::InvalidAssignment(
                "completion wait requires durable task coordination".into(),
            )
        })?;
        let store = coordinator.store().ok_or_else(|| {
            StoreError::InvalidAssignment("completion wait task store is unavailable".into())
        })?;
        let timeout = || async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let (mode, mut pending) = match selection {
            ChildCompletionSelection::Threads { children, targets, mode } => {
                let selected = async {
                    let threads = children.iter().map(ToString::to_string).collect::<Vec<_>>();
                    let bindings = store.select_agent_task_bindings(&root, &threads).await?;
                    select_threads(bindings, children, caller, &root)
                };
                let pending = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(ChildCompletionWait::unopened(
                        CompletionReason::Cancelled, mode, targets,
                    )),
                    _ = timeout() => return Ok(ChildCompletionWait::unopened(
                        CompletionReason::TimedOut, mode, targets,
                    )),
                    selected = selected => {
                        if cancellation.is_cancelled() {
                            return Ok(ChildCompletionWait::unopened(CompletionReason::Cancelled, mode, targets));
                        }
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Ok(ChildCompletionWait::unopened(CompletionReason::TimedOut, mode, targets));
                        }
                        selected?
                    },
                };
                (mode, pending)
            }
            ChildCompletionSelection::Resume(continuation) => {
                let pending = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(ChildCompletionWait::unopened_resume(
                        CompletionReason::Cancelled, continuation,
                    )),
                    _ = timeout() => return Ok(ChildCompletionWait::unopened_resume(
                        CompletionReason::TimedOut, continuation,
                    )),
                    selected = select_exact_attempts(&store, continuation, caller, &root) => {
                        if cancellation.is_cancelled() {
                            return Ok(ChildCompletionWait::unopened_resume(CompletionReason::Cancelled, continuation));
                        }
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Ok(ChildCompletionWait::unopened_resume(CompletionReason::TimedOut, continuation));
                        }
                        selected?
                    },
                };
                (continuation.mode, pending)
            }
        };
        if pending.is_empty() {
            return Err(StoreError::InvalidAssignment(
                "completion targets cannot be empty".into(),
            ).into());
        }
        let mut outcomes = Vec::new();
        let mut completed = vec![false; pending.len()];
        let mut remaining = completed.len();
        let mut failed_attempt = None;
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
                            let read = store.get_agent_attempt(assignment, attempt).await;
                            (position, (index, read))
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
                    let (index, read) = read;
                    let SelectedChild { thread_id, binding } = &pending[index];
                    let (attempt, receipt) = match read {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            failed_attempt = Some(SelectedAttempt {
                                assignment_id: binding.assignment_id,
                                attempt_id: binding.attempt_id,
                                thread_id: *thread_id,
                            });
                            return Err(error);
                        }
                    };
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
                    outcomes.push(ChildOutcome {
                        task_name: binding.agent_path.clone(),
                        thread_id: *thread_id,
                        assignment_id: binding.assignment_id,
                        attempt_id: binding.attempt_id,
                        state: attempt.state,
                        receipt_status: receipt.as_ref().map(|receipt| receipt.status),
                        receipt_available: receipt.is_some(),
                        delivered_as_message: false,
                        result_recovery: stored_attempt_locator(binding.assignment_id, Some(binding.attempt_id)),
                        receipt: receipt.map(Box::new),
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
        let reason = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Ok(CompletionReason::Cancelled),
            _ = timeout() => Ok(CompletionReason::TimedOut),
            outcome = work => outcome.map(|()| CompletionReason::Completed),
        };
        let mut completed = completed.into_iter();
        pending.retain(|_| !completed.next().unwrap_or_else(|| unreachable!("one state per selected binding")));
        let continuation = (!pending.is_empty()).then(|| SelectedContinuation {
            mode,
            pending: pending.iter().map(|child| SelectedAttempt {
                assignment_id: child.binding.assignment_id,
                attempt_id: child.binding.attempt_id,
                thread_id: child.thread_id,
            }).collect(),
        });
        match reason {
            Ok(reason) => Ok(ChildCompletionWait {
                reason,
                mode,
                outcomes,
                obligations: Some(Obligations::Pending(pending)),
                continuation,
                acceptance: Acceptance::NotEvaluated,
            }),
            // Preserve known outcomes and all unfinished exact obligations;
            // neither the failed read nor a missing row is terminal evidence.
            Err(error) => {
                fit_receipts(&mut outcomes, &HashSet::new());
                Err(SelectedWaitError {
                    error,
                    partial_completion: Some(json!({
                        "mode": mode, "outcomes": outcomes, "pending": pending,
                        "continuation": continuation, "failed_attempt": failed_attempt,
                        "acceptance": Acceptance::NotEvaluated,
                    })),
                })
            }
        }
    }
}

fn is_bound_descendant(binding: &AgentTaskBinding, caller: &AgentPath, root: &str) -> bool {
    binding.root_session_id == root
        && super::is_strict_descendant(&binding.agent_path, caller.as_str())
}

fn select_threads(
    bindings: Vec<AgentTaskBinding>,
    children: &[ThreadId],
    caller: &AgentPath,
    root: &str,
) -> StoreResult<Vec<SelectedChild>> {
    let mut by_thread = HashMap::with_capacity(children.len());
    for binding in bindings {
        if is_bound_descendant(&binding, caller, root)
            && let Some(thread_id) = binding.thread_id.as_deref().and_then(|id| ThreadId::from_string(id).ok())
        {
            by_thread.entry(thread_id).or_insert(SelectedChild { thread_id, binding });
        }
    }
    let mut seen = HashSet::with_capacity(by_thread.len());
    children
        .iter()
        .filter(|child| seen.insert(**child))
        .map(|child| {
            // Preserve the caller's order for Any and result envelopes.
            by_thread.remove(child).ok_or_else(|| StoreError::InvalidAssignment(format!(
                "completion target {child} is not a bound descendant of {caller}"
            )))
        })
        .collect()
}

async fn select_exact_attempts(
    store: &codex_agent_task_store::LocalAgentTaskStore,
    continuation: &SelectedContinuation,
    caller: &AgentPath,
    root: &str,
) -> StoreResult<Vec<SelectedChild>> {
    let mut seen = HashSet::with_capacity(continuation.pending.len());
    for target in &continuation.pending {
        if !seen.insert(target.assignment_id) {
            return Err(StoreError::InvalidAssignment(
                "completion continuation cannot repeat an assignment".into(),
            ));
        }
    }
    futures::stream::iter(continuation.pending.iter().copied())
        .map(|target| async move {
            // Resolve authority by immutable assignment identity, not by the
            // path/thread alias or by the current attempt on the binding.
            let unavailable = || StoreError::InvalidAssignment(format!(
                "completion continuation assignment {} no longer has the selected descendant thread binding for {caller}",
                target.assignment_id,
            ));
            let mut binding = store.get_agent_task_binding(target.assignment_id).await?
                .filter(|binding| is_bound_descendant(binding, caller, root))
                .ok_or_else(unavailable)?;
            if binding.thread_id.as_deref() != Some(target.thread_id.to_string().as_str()) {
                return Err(unavailable());
            }
            binding.attempt_id = target.attempt_id;
            // The shared completion loop reads this exact pair. It never
            // treats a valid assignment as evidence that an attempt matches.
            Ok(SelectedChild { thread_id: target.thread_id, binding })
        })
        .buffered(ATTEMPT_READS_IN_FLIGHT)
        .try_collect()
        .await
}
