use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::CodeModeSessionDelegate;
use codex_code_mode::NestedCancellation;
use codex_code_mode::NotificationFuture;
use codex_code_mode::ToolInvocationFuture;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_verification::ledger::CellBinding;
use codex_verification::ledger::Ledger;
use serde_json::Value as JsonValue;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::agents_md::NestedObservation;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::PendingOwnerDrainedContinuation;
use crate::turn_timing::TurnTimingState;

mod nested_call;
mod turn_host;
mod worker;

pub(crate) use worker::CodeModeDispatchWorker;

const DISPATCH_TRACE_TARGET: &str = module_path!();

pub(super) const MAX_PENDING_CONTINUATIONS_PER_CELL: usize = 64;
const MAX_QUEUED_DISPATCHES: usize = 128;

/// Serialize only the capacity check through the first poll, not execution.
/// A single head waiter rechecks packet custody, so coalesced wakes are safe.
#[derive(Default)]
struct LaunchQueue {
    head: tokio::sync::Mutex<()>,
    changed: tokio::sync::Notify,
}

struct CellDispatchState {
    ready: watch::Sender<bool>,
    launches: Arc<LaunchQueue>,
    user_intent_epoch: u64,
    /// Plan fence of the authoring step; unset until the cell is bound.
    plan_sampling: Option<crate::plan_store::PlanSamplingRevision>,
    nested_guidance: NestedObservation,
    parent_timing: Option<Weak<TurnTimingState>>,
    verification: CellBinding,
    environment_scope: Option<(u64, Option<codex_utils_absolute_path::AbsolutePathBuf>)>,
    terminal: bool,
    pending_continuations: Vec<PendingOwnerDrainedContinuation>,
}

type CellDispatchStates = Arc<Mutex<HashMap<CellId, CellDispatchState>>>;

pub(super) struct CodeModeDispatchBroker {
    dispatch_tx: async_channel::Sender<DispatchMessage>,
    dispatch_rx: async_channel::Receiver<DispatchMessage>,
    cells: CellDispatchStates,
    closed_cells: Mutex<Vec<CellId>>,
    dequeue_owner: Arc<Mutex<Option<Arc<()>>>>,
}

impl super::CodeModeService {
    pub(crate) fn bind_cell_verification(&self, cell_id: &str, ledger: &Arc<Ledger>) {
        let mut cells = self.dispatch_broker.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let binding = cells.get_mut(&CellId::new(cell_id.to_owned()))
            .filter(|cell| !cell.terminal)
            .map(|cell| &mut cell.verification);
        CellBinding::register(binding, cell_id, ledger);
    }
}

impl CodeModeDispatchBroker {
    pub(super) fn new() -> Self {
        let (dispatch_tx, dispatch_rx) = async_channel::bounded(MAX_QUEUED_DISPATCHES);
        Self {
            dispatch_tx,
            dispatch_rx,
            cells: Arc::new(Mutex::new(HashMap::new())),
            closed_cells: Mutex::new(Vec::new()),
            dequeue_owner: Arc::new(Mutex::new(None)),
        }
    }

    pub(super) fn mark_cell_ready_for_dispatch(&self, cell_id: &CellId) {
        // Binding precedes readiness. A close in between must not recreate a gate.
        let cells = self.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cell) = cells.get(cell_id)
            && !cell.terminal
        {
            cell.ready.send_replace(true);
        }
    }

    pub(super) fn take_closed_cells(&self) -> Vec<CellId> {
        std::mem::take(&mut *self.closed_cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub(super) fn bind_cell_step(&self, cell_id: &CellId, step: &StepContext) {
        // Publish the authoring step as one snapshot, before opening dispatch.
        let environments = &step.environments;
        let environment_scope = (environments.generation, environments.cwd().cloned());
        let plan_sampling = step.plan_sampling_revision.clone();
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cell = dispatch_state(&mut cells, cell_id);
        cell.environment_scope = Some(environment_scope);
        cell.user_intent_epoch = step.user_intent_epoch;
        cell.plan_sampling = plan_sampling;
        cell.nested_guidance = step.nested_agents_md.clone();
    }

    pub(super) fn bind_cell_parent_timing(&self, cell_id: &CellId, timing: &Arc<TurnTimingState>) {
        if let Some(cell) = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(cell_id)
            && !cell.terminal
            && cell.parent_timing.is_none()
        {
            cell.parent_timing = Some(Arc::downgrade(timing));
        }
    }

    pub(super) fn close_cell(&self, cell_id: &CellId) {
        close_cell(&self.cells, cell_id);
    }

    pub(super) fn record_continuation(
        &self,
        cell_id: &CellId,
        continuation: PendingOwnerDrainedContinuation,
    ) {
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cell) = cells.get_mut(cell_id) else {
            return;
        };
        let Some(identity) = continuation.receipt.runtime_identity() else {
            return;
        };
        // Packet admission charges potential continuation custody before dispatch.
        // Once a receipt exists, keep it until authenticated acknowledgment.
        if !cell
                .pending_continuations
                .iter()
                .any(|pending| pending.receipt.runtime_identity().as_ref() == Some(&identity))
        {
            cell.pending_continuations.push(continuation);
            if cell.pending_continuations.len() == MAX_PENDING_CONTINUATIONS_PER_CELL {
                cell.launches.changed.notify_one();
            }
        }
    }

    pub(super) fn pending_continuation_count(&self, cell_id: &CellId) -> usize {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cell_id)
            .map_or(0, |cell| cell.pending_continuations.len())
    }

    pub(super) fn continuation_snapshot(
        &self,
        cell_id: &CellId,
    ) -> Vec<PendingOwnerDrainedContinuation> {
        let cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cells
            .get(cell_id)
            .map(|cell| cell.pending_continuations.clone())
            .unwrap_or_default()
    }

    pub(super) fn acknowledge_continuations(
        &self,
        cell_id: &CellId,
        accepted: &[codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt],
    ) {
        if accepted.is_empty() {
            return;
        }
        let identities = accepted
            .iter()
            .filter_map(
                codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt::runtime_identity,
            )
            .collect::<std::collections::HashSet<_>>();
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove = cells.get_mut(cell_id).is_some_and(|cell| {
            cell.pending_continuations.retain(|pending| {
                pending
                    .receipt
                    .runtime_identity()
                    .is_none_or(|identity| !identities.contains(&identity))
            });
            cell.launches.changed.notify_one();
            cell.terminal && cell.pending_continuations.is_empty()
        });
        if remove {
            cells.remove(cell_id);
        }
    }
}

fn dispatch_state<'a>(
    cells: &'a mut HashMap<CellId, CellDispatchState>,
    cell_id: &CellId,
) -> &'a mut CellDispatchState {
    cells
        .entry(cell_id.clone())
        .or_insert_with(|| CellDispatchState {
            ready: watch::channel(false).0,
            launches: Arc::default(),
            user_intent_epoch: 0,
            plan_sampling: None,
            nested_guidance: NestedObservation::default(),
            parent_timing: None,
            verification: CellBinding::default(),
            environment_scope: None,
            terminal: false,
            pending_continuations: Vec::new(),
        })
}

fn close_cell(cells: &Mutex<HashMap<CellId, CellDispatchState>>, cell_id: &CellId) {
    let mut cells = match cells.lock() {
        Ok(cells) => cells,
        Err(poisoned) => poisoned.into_inner(),
    };
    let remove = cells.get_mut(cell_id).is_some_and(|cell| {
        cell.terminal = true;
        cell.parent_timing = None;
        cell.verification.close(cell_id.as_str());
        cell.ready.send_replace(false);
        cell.pending_continuations.is_empty()
    });
    if remove {
        cells.remove(cell_id);
    }
}

/// Typed failure for a nested call stopped by this dispatcher, so the cell
/// receives the same code whichever side observes cancellation first.
/// `admitted` means the call may have started and its effects are unknown.
fn nested_tool_failure(
    cell_id: &CellId,
    code: ToolFailureCode,
    message: &str,
    admitted: bool,
) -> ToolFailure {
    let mut failure = if admitted {
        ToolFailure::new(code, message)
    } else {
        ToolFailure::no_effects(code, message)
    };
    failure.details = Some(serde_json::json!({"cell_id": cell_id.as_str()}));
    failure
}

fn nested_tool_cancelled(cell_id: &CellId, admitted: bool) -> String {
    nested_tool_failure(
        cell_id,
        ToolFailureCode::Cancelled,
        "code mode nested tool call cancelled",
        admitted,
    ).model_message()
}

const NOTIFICATION_CANCELLED: &str = "code mode notification cancelled";

impl CodeModeSessionDelegate for CodeModeDispatchBroker {
    fn invoke_tool<'a>(
        &'a self,
        invocation: CodeModeNestedToolCall,
        cancellation: NestedCancellation,
    ) -> ToolInvocationFuture<'a> {
        Box::pin(async move {
            let cell_id = invocation.cell_id.clone();
            let runtime_call_id = invocation.runtime_tool_call_id.clone();
            let failure = |code, message: &str, admitted: bool| {
                nested_tool_failure(&cell_id, code, message, admitted).model_message()
            };
            if cancellation.is_cancelled() {
                return Err(nested_tool_cancelled(&cell_id, /*admitted*/ false));
            }
            let cancellation_token = cancellation.token().clone();
            let (response_tx, response_rx) = oneshot::channel();
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return Err(nested_tool_cancelled(&cell_id, /*admitted*/ false)),
                sent = self.dispatch_tx
                .send(DispatchMessage::InvokeTool {
                    invocation: Box::new(invocation),
                    cancellation: cancellation.clone(),
                    enqueued_at: Instant::now(),
                    response_tx,
                }) => sent.map_err(|_| failure(ToolFailureCode::RetryableFailure, "code mode nested tool dispatcher is unavailable", false))?,
            }
            tokio::select! {
                // The worker drops a cancelled message, so its receive error
                // can be ready together with the cancellation branch.
                response = response_rx => {
                    let (response, release_on_handoff) = response.map_err(|_| if cancellation_token.is_cancelled() {
                        nested_tool_cancelled(&cell_id, /*admitted*/ true)
                    } else {
                        failure(ToolFailureCode::UncertainEffects, "code mode nested tool dispatcher stopped", true)
                    })?;
                    if let Some(timing) = release_on_handoff {
                        timing.record_nested_result_release(cell_id.as_str(), &runtime_call_id);
                    }
                    response
                },
                _ = cancellation_token.cancelled() => {
                    Err(nested_tool_cancelled(&cell_id, /*admitted*/ true))
                }
            }
        })
    }

    fn notify<'a>(
        &'a self,
        call_id: String,
        cell_id: CellId,
        text: String,
        cancellation_token: CancellationToken,
    ) -> NotificationFuture<'a> {
        Box::pin(async move {
            if cancellation_token.is_cancelled() {
                return Err(NOTIFICATION_CANCELLED.to_string());
            }
            let (response_tx, response_rx) = oneshot::channel();
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return Err(NOTIFICATION_CANCELLED.to_string()),
                sent = self.dispatch_tx
                .send(DispatchMessage::Notify {
                    call_id,
                    cell_id,
                    text,
                    cancellation_token: cancellation_token.clone(),
                    response_tx,
                }) => sent.map_err(|_| "code mode notification dispatcher is unavailable".to_string())?,
            }
            tokio::select! {
                response = response_rx => response
                    .map_err(|_| "code mode notification dispatcher stopped".to_string())?,
                _ = cancellation_token.cancelled() => {
                    Err(NOTIFICATION_CANCELLED.to_string())
                }
            }
        })
    }

    fn nested_parent_joined(
        &self,
        cell_id: &CellId,
        runtime_tool_call_id: &str,
        suspended_at: Instant,
        resumed_at: Instant,
    ) {
        let timing = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cell_id)
            .and_then(|cell| cell.parent_timing.as_ref())
            .and_then(Weak::upgrade);
        if let Some(timing) = timing {
            timing.record_nested_parent_join(
                cell_id.as_str(),
                runtime_tool_call_id,
                suspended_at,
                resumed_at,
            );
        }
    }

    fn nested_parent_unavailable(&self, cell_id: &CellId, call: &str, reason: codex_code_mode::host::NestedParentGap) {
        use codex_code_mode::host::NestedParentGap as Gap;
        use codex_turn_timing::NestedParentGap;
        let timing = self.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cell_id).and_then(|cell| cell.parent_timing.as_ref()).and_then(Weak::upgrade);
        if let Some(timing) = timing {
            timing.record_nested_parent_unavailable(cell_id.as_str(), call, match reason {
                Gap::Cancelled => NestedParentGap::Cancelled,
                Gap::NoPendingSuspension => NestedParentGap::NoPendingSuspension,
                Gap::TimingUnavailable => NestedParentGap::TimingUnavailable,
            });
        }
    }

    fn cell_closed(&self, cell_id: &CellId) {
        self.close_cell(cell_id);
        self.closed_cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(cell_id.clone());
    }
}

type NestedDispatchReply = (Result<JsonValue, String>, Option<Arc<TurnTimingState>>);

enum DispatchMessage {
    InvokeTool {
        invocation: Box<CodeModeNestedToolCall>,
        cancellation: NestedCancellation,
        enqueued_at: Instant,
        response_tx: oneshot::Sender<NestedDispatchReply>,
    },
    Notify {
        call_id: String,
        cell_id: CellId,
        text: String,
        cancellation_token: CancellationToken,
        response_tx: oneshot::Sender<Result<(), String>>,
    },
}
