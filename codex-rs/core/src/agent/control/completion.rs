//! Owns watching selected children until their exact attempts end.
//! No tasks are spawned: dropping the watch unregisters the store subscription. The stream
//! position is captured before any attempt is read, so nothing that ends in between is missed.

use super::AgentControl;
use crate::agent::attempt_result::INLINE_RECEIPT_BYTES;
use crate::agent::attempt_result::SourceLists;
use crate::agent::attempt_result::receipt_matches_binding;
use crate::agent::attempt_result::stored_attempt_locator;
use crate::tools::context::encoded_size_at_most;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use codex_agent_task_store::WakeEventId;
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
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const ATTEMPT_READS_IN_FLIGHT: usize = 8;
/// A busy database answers within these. What fails after them is reported instead of waited for.
const READ_RETRIES: [Duration; 3] =
    [Duration::from_millis(200), Duration::from_secs(1), Duration::from_secs(3)];
/// Consecutive failures of the event stream that a watch bridges by reading the attempts again.
const MAX_STREAM_FAILURES: u32 = 10;
const STREAM_RETRY: Duration = Duration::from_secs(3);

pub(crate) const COMPLETE_ATTEMPT: &str =
    "Complete sealed attempt (agent_task/get snapshot; not acceptance). Reuse without refetching:";
pub(crate) const PARTIAL_ATTEMPT: &str =
    "Partial attempt; not acceptance. Use the pinned agent_task/get for the complete seal.";

/// A child whose attempt has not ended. Keep the validated thread identity alongside the
/// durable binding.
struct SelectedChild {
    thread_id: ThreadId,
    binding: AgentTaskBinding,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ChildOutcome {
    task_name: String,
    thread_id: ThreadId,
    assignment_id: AssignmentId,
    pub(crate) attempt_id: AttemptId,
    /// Absent when the store could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<AttemptState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable: Option<String>,
    receipt_status: Option<AgentStatusClaim>,
    receipt_available: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    delivered_as_message: bool,
    /// An earlier wait returned it, or its message was read before this wait began.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) returned_before: bool,
    result_recovery: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<Box<AgentReceipt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_batch_recovery: Option<Value>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct PendingChild {
    pub(crate) task_name: String,
    /// Absent while the worker is queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thread_id: Option<ThreadId>,
}

/// A queued worker that ended without starting, and why.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct NotStartedChild {
    pub(crate) task_name: String,
    pub(crate) reason: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ChildCompletionWait {
    pub(crate) reason: CompletionReason,
    pub(crate) outcomes: Vec<ChildOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) not_started: Vec<NotStartedChild>,
    pub(crate) pending: Vec<PendingChild>,
    // A sealed producer receipt is not an integration/review verdict.
    pub(crate) acceptance: Acceptance,
}

impl ChildCompletionWait {
    pub(crate) fn terminal_attempts(&self) -> HashMap<AssignmentId, AttemptId> {
        self.outcomes.iter().filter(|row| row.state.is_some())
            .map(|row| (row.assignment_id, row.attempt_id)).collect()
    }

    pub(crate) fn receiver_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.outcomes.iter().map(|row| row.thread_id)
            .chain(self.pending.iter().filter_map(|child| child.thread_id))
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

/// Leaves out every receipt that a message carries, and the source lists from the others.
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
        let lists = SourceLists::take(&mut receipt);
        if let Some(bytes) = encoded_size_at_most(&receipt, budget) {
            budget -= bytes;
            outcome.receipt = Some(receipt);
        } else {
            lists.restore(&mut receipt);
            omitted.push(*receipt);
        }
    }
    omitted
}

/// The attempts one wait is for. Children can join while it runs. Every method can be dropped at
/// an await point and called again without losing an outcome.
pub(crate) struct ChildWatch {
    store: Arc<LocalAgentTaskStore>,
    root: String,
    caller: AgentPath,
    cursor: Option<WakeEventId>,
    pending: Vec<SelectedChild>,
    changed: HashSet<AssignmentId>,
    stream_failures: u32,
    pub(crate) outcomes: Vec<ChildOutcome>,
}

impl AgentControl {
    pub(crate) async fn watch_children(&self, caller: AgentPath) -> StoreResult<ChildWatch> {
        let coordinator = self.task_coordinator();
        let (Some(root), Some(store)) = (coordinator.root_session_id(), coordinator.store()) else {
            return Err(StoreError::InvalidAssignment("completion wait task store is unavailable".into()));
        };
        let cursor = store.current_wake_cursor(&root).await?;
        Ok(ChildWatch {
            store, root, caller, cursor,
            pending: Vec::new(),
            changed: HashSet::new(),
            stream_failures: 0,
            outcomes: Vec::new(),
        })
    }
}

impl ChildWatch {
    /// The children whose current attempt is still open.
    pub(crate) async fn add_open(&mut self) -> StoreResult<()> {
        let bindings = self.store.list_agent_task_bindings(self.root.clone()).await?
            .into_iter()
            .filter(|binding| is_bound_descendant(binding, &self.caller, &self.root))
            .collect::<Vec<_>>();
        let assignments = bindings.iter().map(|binding| binding.assignment_id).collect::<Vec<_>>();
        let attempts = self.store.observe_spawn_attempts(&self.root, &assignments).await?;
        let mut open = bindings.into_iter()
            .filter(|binding| attempts.get(&binding.assignment_id) == Some(&(binding.attempt_id, AttemptState::Active)))
            .filter_map(selected_child)
            .collect::<Vec<_>>();
        open.sort_by(|left, right| left.binding.agent_path.cmp(&right.binding.agent_path));
        self.join(open);
        Ok(())
    }

    /// Pins the current attempt of each of these children.
    pub(crate) async fn add(&mut self, threads: &[ThreadId]) -> StoreResult<()> {
        let names = threads.iter().map(ToString::to_string).collect::<Vec<_>>();
        let mut by_thread = self.store.select_agent_task_bindings(&self.root, &names).await?
            .into_iter()
            .filter(|binding| is_bound_descendant(binding, &self.caller, &self.root))
            .filter_map(selected_child)
            .map(|child| (child.thread_id, child))
            .collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        let children = threads.iter().filter(|thread| seen.insert(**thread)).map(|thread| {
            by_thread.remove(thread).ok_or_else(|| StoreError::InvalidAssignment(format!(
                "completion target {thread} is not a bound descendant of {}", self.caller,
            )))
        }).collect::<StoreResult<Vec<_>>>()?;
        self.join(children);
        Ok(())
    }

    fn join(&mut self, children: Vec<SelectedChild>) {
        for child in children {
            let attempt = child.binding.attempt_id;
            if self.pending.iter().all(|known| known.binding.attempt_id != attempt)
                && self.outcomes.iter().all(|known| known.attempt_id != attempt)
            {
                self.changed.insert(child.binding.assignment_id);
                self.pending.push(child);
            }
        }
    }

    pub(crate) fn pending_threads(&self) -> Vec<ThreadId> {
        self.pending.iter().map(|child| child.thread_id).collect()
    }

    pub(crate) fn pending_children(&self) -> Vec<PendingChild> {
        self.pending.iter().map(|child| PendingChild {
            task_name: child.binding.agent_path.clone(),
            thread_id: Some(child.thread_id),
        }).collect()
    }

    /// Reads the attempts that may have changed and moves those that ended to `outcomes`.
    pub(crate) async fn read_changed(&mut self) {
        let store = &self.store;
        let reads = self.pending.iter()
            .filter(|child| self.changed.contains(&child.binding.assignment_id))
            .map(|child| (child.binding.assignment_id, child.binding.attempt_id))
            .collect::<Vec<_>>();
        let read = futures::stream::iter(reads)
            .map(|(assignment, attempt)| async move {
                (attempt, read_attempt(store, assignment, attempt).await)
            })
            .buffered(ATTEMPT_READS_IN_FLIGHT)
            .collect::<HashMap<_, _>>()
            .await;
        // No await below: what was read is either all published or read again.
        self.changed.clear();
        for child in std::mem::take(&mut self.pending) {
            match read.get(&child.binding.attempt_id) {
                None | Some(Ok((AttemptState::Active, _))) => self.pending.push(child),
                Some(Ok((state, receipt))) => {
                    let receipt = receipt.clone().filter(|receipt| receipt_matches_binding(receipt, &child.binding));
                    record_join(&child, *state, receipt.is_some());
                    self.outcomes.push(child.ended(Some(*state), receipt, None));
                }
                Some(Err(error)) => self.outcomes.push(child.ended(None, None, Some(error.clone()))),
            }
        }
    }

    /// Returns when one of the attempts may have changed.
    pub(crate) async fn next_change(&mut self) -> StoreResult<()> {
        loop {
            match self.store.wait_for_wake_events(self.root.clone(), self.cursor).await {
                Ok(wake) => {
                    self.stream_failures = 0;
                    self.cursor = wake.latest_event_id;
                    let named = wake.updated_agents.iter().map(|event| event.assignment_id).collect::<HashSet<_>>();
                    self.changed.extend(self.pending.iter()
                        .map(|child| child.binding.assignment_id)
                        .filter(|assignment| wake.lost_to_retention_count > 0 || named.contains(assignment)));
                    if !self.changed.is_empty() {
                        return Ok(());
                    }
                }
                Err(error) if self.stream_failures < MAX_STREAM_FAILURES => {
                    tracing::warn!(%error, "agent events could not be read; the awaited attempts are read again");
                    tokio::time::sleep(STREAM_RETRY).await;
                    self.stream_failures += 1;
                    self.changed.extend(self.pending.iter().map(|child| child.binding.assignment_id));
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl SelectedChild {
    fn ended(
        self,
        state: Option<AttemptState>,
        receipt: Option<AgentReceipt>,
        unavailable: Option<String>,
    ) -> ChildOutcome {
        ChildOutcome {
            thread_id: self.thread_id,
            assignment_id: self.binding.assignment_id,
            attempt_id: self.binding.attempt_id,
            result_recovery: stored_attempt_locator(self.binding.assignment_id, Some(self.binding.attempt_id)),
            task_name: self.binding.agent_path,
            state,
            unavailable,
            receipt_status: receipt.as_ref().map(|receipt| receipt.status),
            receipt_available: receipt.is_some(),
            delivered_as_message: false,
            returned_before: false,
            receipt: receipt.map(Box::new),
            receipt_batch_recovery: None,
        }
    }
}

async fn read_attempt(
    store: &LocalAgentTaskStore,
    assignment: AssignmentId,
    attempt: AttemptId,
) -> Result<(AttemptState, Option<AgentReceipt>), String> {
    let mut retries = READ_RETRIES.iter();
    loop {
        let error = match store.get_agent_attempt(assignment, attempt).await {
            Ok((attempt, receipt)) => return Ok((attempt.state, receipt)),
            Err(error) => error,
        };
        let Some(pause) = retries.next() else { return Err(error.to_string()) };
        tracing::warn!(%error, %attempt, "an awaited attempt could not be read; trying again");
        tokio::time::sleep(*pause).await;
    }
}

fn record_join(child: &SelectedChild, state: AttemptState, receipt_available: bool) {
    let Some(timing) = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing() else { return };
    let Some(turn) = timing.turn_timing_state() else { return };
    let execution = &timing.execution_id().0;
    turn.record_causal_agent(
        CausalAgentKind::Join.as_str(),
        &child.thread_id.to_string(),
        execution,
        turn.monotonic_offset_ms(),
    );
    let state = match state {
        AttemptState::Active => return,
        AttemptState::Completed => observations::AgentJoinState::Completed,
        AttemptState::NeedsMain => observations::AgentJoinState::NeedsMain,
        AttemptState::Violated => observations::AgentJoinState::Violated,
        AttemptState::Abandoned => observations::AgentJoinState::Abandoned,
    };
    if observations::terminal_enabled() {
        turn.observe_agent_joined(
            execution,
            observations::AgentJoinObservation {
                child_thread_id: child.thread_id,
                assignment_id: child.binding.assignment_id.as_uuid(),
                attempt_id: child.binding.attempt_id.as_uuid(),
                state,
                receipt_available,
            },
        );
    }
}

fn is_bound_descendant(binding: &AgentTaskBinding, caller: &AgentPath, root: &str) -> bool {
    binding.root_session_id == root
        && super::is_strict_descendant(&binding.agent_path, caller.as_str())
}

fn selected_child(binding: AgentTaskBinding) -> Option<SelectedChild> {
    let thread_id = ThreadId::from_string(binding.thread_id.as_deref()?).ok()?;
    Some(SelectedChild { thread_id, binding })
}
