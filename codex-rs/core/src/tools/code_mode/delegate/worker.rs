//! The per-turn worker that owns the dispatch queue.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use codex_code_mode::CellId;
use codex_code_mode::NestedTransportOutcome;
use codex_protocol::tool_failure::ToolFailureCode;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::super::ExecContext;
use super::super::PUBLIC_TOOL_NAME;
use super::CellDispatchState;
use super::CodeModeDispatchBroker;
use super::DispatchMessage;
use super::dispatch_state;
use super::nested_tool_failure;
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::code_mode::delegate::nested_call::DispatchProgress;
use crate::tools::code_mode::delegate::nested_call::NestedDispatchObservation;
use crate::tools::code_mode::delegate::nested_call::duration_ms;
use crate::tools::code_mode::delegate::nested_call::invoke_with_user_intent;
use crate::tools::code_mode::delegate::turn_host::CoreTurnHost;

const CELL_SCOPE_CHANGED: &str =
    "code mode cell execution directory or scope changed; start a new cell for the current scope";
const LAUNCH_ADMISSION_EXPIRED: &str =
    "Code Mode command launch admission reached its nested deadline return margin; execution did not start";

impl CodeModeDispatchBroker {
    pub(in crate::tools::code_mode) fn start_turn_worker(
        &self,
        exec: ExecContext,
        step_context: Arc<StepContext>,
        tracker: SharedTurnDiffTracker,
        request_signals: crate::session::turn_execution::SamplingRequestSignalCollector,
    ) -> CodeModeDispatchWorker {
        // Replacement and dequeue share one synchronous fence. Tasks already
        // admitted by the old owner retain their context and effects; it can
        // never take another queued message after this handoff.
        let owner = Arc::new(());
        {
            let mut current = self
                .dequeue_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cleanup_terminal_cells(&self.cells);
            *current = Some(Arc::clone(&owner));
        }
        let environment_scope = (
            step_context.environments.generation,
            step_context.environments.cwd().cloned(),
        );
        let tool_runtime = ToolCallRuntime::new(Arc::clone(&exec.session), step_context, tracker)
            .with_sampling_request_signals(request_signals);
        let host = Arc::new(CoreTurnHost { exec, tool_runtime });
        let dispatch_rx = self.dispatch_rx.clone();
        let cells = Arc::clone(&self.cells);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let dequeue_owner = Arc::clone(&self.dequeue_owner);
        let worker_owner = Arc::clone(&owner);
        tokio::spawn(async move {
            loop {
                let receive = dispatch_rx.recv();
                tokio::pin!(receive);
                let receive = std::future::poll_fn(|cx| {
                    let current = dequeue_owner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !current
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &worker_owner))
                    {
                        return std::task::Poll::Ready(None);
                    }
                    std::future::Future::poll(receive.as_mut(), cx).map(Result::ok)
                });
                let message = tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    message = receive => message,
                };
                let Some(message) = message else {
                    break;
                };
                if message.cancelled() {
                    continue;
                }
                match message {
                    DispatchMessage::Notify {
                        call_id,
                        cell_id,
                        text,
                        cancellation_token,
                        response_tx,
                    } => {
                        let host = Arc::clone(&host);
                        let cells = Arc::clone(&cells);
                        tokio::spawn(async move {
                            let ready = wait_until_cell_ready_for_dispatch(
                                &cells,
                                &cell_id,
                                &cancellation_token,
                            )
                            .await;
                            let response = if ready {
                                tokio::select! {
                                    biased;
                                    _ = cancellation_token.cancelled() => {
                                        Err(super::NOTIFICATION_CANCELLED.to_string())
                                    }
                                    response = host.notify(call_id.clone(), cell_id.clone(), text) => {
                                        if let Err(message) = &response {
                                            host.exec.report_failure("notification", &call_id, cell_id.as_str(), message);
                                        }
                                        response
                                    },
                                }
                            } else {
                                Err(super::NOTIFICATION_CANCELLED.to_string())
                            };
                            let _ = response_tx.send(response);
                        });
                    }
                    DispatchMessage::InvokeTool {
                        invocation,
                        cancellation,
                        enqueued_at,
                        mut response_tx,
                    } => {
                        let invocation = *invocation;
                        let host = Arc::clone(&host);
                        let cells = Arc::clone(&cells);
                        let environment_scope = environment_scope.clone();
                        tokio::spawn(async move {
                            let cancellation_token = cancellation.token().clone();
                            let dequeued_at = Instant::now();
                            let cell_id = invocation.cell_id.clone();
                            let runtime_tool_call_id = invocation.runtime_tool_call_id.clone();
                            let tool_name = invocation.tool_name.clone();
                            let mut observation = NestedDispatchObservation {
                                journal: codex_protocol::timing::observations::runtime_async_enabled().then(||
                                    codex_protocol::timing::observations::Span::start_queued("nested_dispatch",
                                        &host.exec.session.thread_id.to_string(), &host.exec.turn.sub_id,
                                        &runtime_tool_call_id, serde_json::json!({"cell_id":cell_id.to_string(),
                                            "shared_ns":codex_code_mode::shared_monotonic_now(),
                                            "queue_started_process_ns":codex_protocol::timing::process_monotonic_ns_at(enqueued_at)}))),
                                turn_id: host.exec.turn.sub_id.clone(),
                                cell_id: cell_id.to_string(),
                                call_id: runtime_tool_call_id.clone(),
                                tool_name: tool_name.to_string(),
                                enqueued_at,
                                progress: DispatchProgress::ReadinessGate,
                            };
                            info!(target: super::DISPATCH_TRACE_TARGET, {
                                event.name = "codex.code_mode_nested_tool.dispatch",
                                turn_id = %host.exec.turn.sub_id,
                                runtime_cell_id = %cell_id,
                                runtime_tool_call_id = %runtime_tool_call_id,
                                tool_name = %tool_name,
                                dispatch_queue_ms = duration_ms(
                                    dequeued_at.saturating_duration_since(enqueued_at),
                                ),
                            }, "code mode nested tool dispatched"
                            );
                            let ready = wait_until_cell_ready_for_dispatch(
                                &cells,
                                &cell_id,
                                &cancellation_token,
                            )
                            .await;
                            if !ready {
                                observation.progress = DispatchProgress::GateCancelled;
                                let _ = response_tx.send((
                                    Err(super::nested_tool_cancelled(&cell_id, /*admitted*/ false)),
                                    None,
                                ));
                                return;
                            }
                            let launch_bound = host.tool_runtime.native_name(&tool_name)
                                .filter(|name| codex_code_mode::is_command_launch_name(name))
                                .and_then(|_| crate::unified_exec::nested_poll_bound(invocation.nested_deadline))
                                .filter(|bound| *bound > tokio::time::Instant::now());
                            let binding = cells
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(&cell_id)
                                .filter(|cell| !cell.terminal)
                                .map(|cell| (
                                    cell.environment_scope.as_ref().is_none_or(|scope| scope == &environment_scope),
                                    cell.user_intent_epoch,
                                    cell.plan_sampling.clone(),
                                    cell.nested_guidance.clone(),
                                    Arc::clone(&cell.launches),
                                    launch_bound.map(|bound| (bound, cell.ready.subscribe())),
                                ));
                            let Some((scope_matches, authoring_epoch, authoring_plan, nested_guidance, launches, launch)) = binding else {
                                observation.progress = DispatchProgress::GateCancelled;
                                let _ = response_tx.send((Err(super::nested_tool_cancelled(&cell_id, false)), None));
                                return;
                            };
                            if !scope_matches {
                                observation.progress = DispatchProgress::ScopeRefused;
                                let message = CELL_SCOPE_CHANGED;
                                host.exec.report_failure(&observation.tool_name, &runtime_tool_call_id, cell_id.as_str(), message);
                                let _ = response_tx.send((Err(nested_tool_failure(
                                    &cell_id,
                                    ToolFailureCode::StaleInput,
                                    message,
                                    /*admitted*/ false,
                                ).model_message()), None));
                                return;
                            }
                            let mut launch_turn = None;
                            if let Some((bound, mut ready)) = launch {
                                let input = &host.exec.session.input_queue;
                                let wait = launches.enter(&host.exec, &cell_id);
                                tokio::select! {
                                    biased;
                                    _ = response_tx.closed() => return,
                                    _ = cancellation_token.cancelled() => {
                                        observation.progress = DispatchProgress::GateCancelled;
                                        let _ = response_tx.send((Err(super::nested_tool_cancelled(&cell_id, false)), None));
                                        return;
                                    }
                                    _ = ready.wait_for(|open| !*open) => {
                                        observation.progress = DispatchProgress::GateCancelled;
                                        let _ = response_tx.send((Err(super::nested_tool_cancelled(&cell_id, false)), None));
                                        return;
                                    }
                                    // Fall through to the existing typed steering refusal.
                                    _ = input.wait_for_user_intent_change(authoring_epoch) => {}
                                    result = tokio::time::timeout_at(bound, wait) => {
                                        if let Ok(turn) = result && tokio::time::Instant::now() < bound {
                                            launch_turn = Some(turn);
                                        } else {
                                            observation.progress = DispatchProgress::GateTimedOut;
                                        }
                                    }
                                }
                                // Drop the readiness watch borrow before async failure accounting.
                                if matches!(observation.progress, DispatchProgress::GateTimedOut) {
                                    let message = LAUNCH_ADMISSION_EXPIRED;
                                    let mut failure = nested_tool_failure(&cell_id, ToolFailureCode::TimedOut, message, false);
                                    failure.dispatch_state = Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted);
                                    // Block even a caught timeout before returning it to JS. No packet
                                    // ordinal, workspace observation or tool execution was admitted.
                                    let service = &host.exec.session.services.code_mode_service;
                                    if let Some(metrics) = service.lock_packets().metrics_mut(cell_id.as_str()) {
                                        metrics.delivery_blocked = true;
                                    }
                                    let call_id = format!("{PUBLIC_TOOL_NAME}-{}-{runtime_tool_call_id}", cell_id.as_str());
                                    host.tool_runtime.record_code_mode_failure(
                                        (cell_id.as_str(), &call_id, false), &tool_name,
                                        None, None, message, Some(&failure),
                                    ).await;
                                    host.exec.report_failure(&observation.tool_name, &runtime_tool_call_id, cell_id.as_str(), message);
                                    let _ = response_tx.send((Err(failure.model_message()), None));
                                    return;
                                }
                            }
                            let child_started_at = Instant::now();
                            observation.progress = DispatchProgress::ChildExecution;
                            info!(target: super::DISPATCH_TRACE_TARGET, {
                                event.name = "codex.code_mode_nested_tool.child_start",
                                turn_id = %host.exec.turn.sub_id,
                                runtime_cell_id = %cell_id,
                                runtime_tool_call_id = %runtime_tool_call_id,
                                tool_name = %tool_name,
                                dispatch_gate_ms = duration_ms(
                                    child_started_at.saturating_duration_since(dequeued_at),
                                ),
                            }, "code mode nested tool child started"
                            );
                            let mut release_on_handoff = false;
                            let response = {
                                let invocation = invoke_with_user_intent(
                                    &host.exec,
                                    &cell_id,
                                    &observation,
                                    authoring_epoch,
                                    launch_turn,
                                    &cancellation_token,
                                    host.invoke_tool(
                                        invocation,
                                        cancellation,
                                        authoring_epoch,
                                        authoring_plan,
                                        nested_guidance,
                                        &mut release_on_handoff,
                                    ),
                                );
                                tokio::pin!(invocation);
                                tokio::select! {
                                    biased;
                                    response = &mut invocation => response,
                                    _ = cancellation_token.cancelled() => {
                                        // Keep polling the same owner future so
                                        // ToolCallRuntime can finish bounded
                                        // process/runtime cleanup before this
                                        // dispatch task releases its handles.
                                        let _ = invocation.await;
                                        Err(super::nested_tool_cancelled(&cell_id, /*admitted*/ true))
                                    }
                                }
                            };
                            launches.changed.notify_one();
                            let child_completed_at = Instant::now();
                            let outcome = NestedTransportOutcome::from_result(&response);
                            let status = outcome.as_str();
                            observation.progress = DispatchProgress::ChildReturned(outcome);
                            info!(target: super::DISPATCH_TRACE_TARGET, {
                                event.name = "codex.code_mode_nested_tool.child_end",
                                turn_id = %host.exec.turn.sub_id,
                                runtime_cell_id = %cell_id,
                                runtime_tool_call_id = %runtime_tool_call_id,
                                tool_name = %tool_name,
                                status,
                                child_runtime_ms = duration_ms(
                                    child_completed_at.saturating_duration_since(child_started_at),
                                ),
                            }, "code mode nested tool child ended"
                            );
                            let delivery_started_at = Instant::now();
                            let timing = release_on_handoff
                                .then(|| Arc::clone(&host.exec.turn.turn_timing_state));
                            let response_delivered = response_tx.send((response, timing)).is_ok();
                            let delivered_at = Instant::now();
                            observation.progress = DispatchProgress::ResponseEnqueue(outcome);
                            info!(target: super::DISPATCH_TRACE_TARGET, {
                                event.name = "codex.code_mode_nested_tool",
                                turn_id = %host.exec.turn.sub_id,
                                runtime_cell_id = %cell_id,
                                runtime_tool_call_id = %runtime_tool_call_id,
                                tool_name = %tool_name,
                                status,
                                dispatch_queue_ms = duration_ms(
                                    dequeued_at.saturating_duration_since(enqueued_at),
                                ),
                                dispatch_gate_ms = duration_ms(
                                    child_started_at.saturating_duration_since(dequeued_at),
                                ),
                                child_runtime_ms = duration_ms(
                                    child_completed_at.saturating_duration_since(child_started_at),
                                ),
                                wrapper_enqueue_ms = duration_ms(
                                    delivered_at.saturating_duration_since(delivery_started_at),
                                ),
                                total_ms = duration_ms(
                                    delivered_at.saturating_duration_since(enqueued_at),
                                ),
                                response_enqueued = response_delivered,
                            }, "code mode nested tool transport completed"
                            );
                        });
                    }
                }
            }
            let current = dequeue_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &worker_owner))
            {
                cleanup_terminal_cells(&cells);
            }
        });
        CodeModeDispatchWorker {
            shutdown_tx: Some(shutdown_tx),
            dequeue_owner: Arc::clone(&self.dequeue_owner),
            owner,
        }
    }
}

fn cleanup_terminal_cells(cells: &Mutex<HashMap<CellId, CellDispatchState>>) {
    cells
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        // A sampling-worker boundary is not an acknowledgment. Retire only
        // execution readiness; exact pages stay until their normal merge/ack.
        .retain(|_, cell| !cell.terminal || !cell.pending_continuations.is_empty());
}

async fn wait_until_cell_ready_for_dispatch(
    cells: &Mutex<HashMap<CellId, CellDispatchState>>,
    cell_id: &CellId,
    cancellation_token: &CancellationToken,
) -> bool {
    let mut ready_rx = {
        let mut cells = cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Revocation precedes cell_closed. Checking under the registry lock
        // prevents a delayed callback from recreating a removed dispatch gate.
        if cancellation_token.is_cancelled() {
            return false;
        }
        dispatch_state(&mut cells, cell_id).ready.subscribe()
    };
    loop {
        {
            let cells = cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if cancellation_token.is_cancelled()
                || cells.get(cell_id).is_none_or(|cell| cell.terminal)
            {
                return false;
            }
            if *ready_rx.borrow_and_update() {
                return true;
            }
        }
        tokio::select! {
            changed = ready_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            _ = cancellation_token.cancelled() => return false,
        }
    }
}

pub(crate) struct CodeModeDispatchWorker {
    shutdown_tx: Option<oneshot::Sender<()>>,
    dequeue_owner: Arc<Mutex<Option<Arc<()>>>>,
    owner: Arc<()>,
}

impl Drop for CodeModeDispatchWorker {
    fn drop(&mut self) {
        let mut current = self
            .dequeue_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.owner))
        {
            *current = None;
        }
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
    }
}

impl DispatchMessage {
    fn cancelled(&self) -> bool {
        match self {
            Self::InvokeTool {
                cancellation,
                response_tx,
                ..
            } => cancellation.is_cancelled() || response_tx.is_closed(),
            Self::Notify {
                cancellation_token,
                response_tx,
                ..
            } => cancellation_token.is_cancelled() || response_tx.is_closed(),
        }
    }
}
