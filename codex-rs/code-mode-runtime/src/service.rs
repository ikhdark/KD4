//! The in-process session that serves protocol calls.

mod protocol_conversion;

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeNestedToolCall;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::DEFAULT_EXEC_YIELD_TIME_MS;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::RuntimeResponse;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use serde_json::Value as JsonValue;
use tokio_util::sync::CancellationToken;

use crate::session_runtime as runtime;
use crate::session_runtime::SessionRuntime;
use protocol_conversion::missing_cell_response;
use protocol_conversion::protocol_cell_id;
use protocol_conversion::runtime_cell_id;
use protocol_conversion::runtime_request;
use protocol_conversion::runtime_response;
use protocol_conversion::wait_outcome;

/// Runs sessions on V8 in this process. The host serves its sessions with it;
/// Codex reaches it only through the host.
pub struct InProcessCodeModeSession {
    runtime: SessionRuntime<ProtocolDelegate>,
}

impl InProcessCodeModeSession {
    pub fn with_delegate_and_task_failure_handler(
        delegate: Arc<dyn CodeModeSessionDelegate>,
        task_failure_handler: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self {
            runtime: SessionRuntime::new(
                Arc::new(ProtocolDelegate { delegate }),
                task_failure_handler,
            ),
        }
    }

    pub async fn execute(&self, request: ExecuteRequest) -> Result<StartedCell, String> {
        let yield_time_ms = request.yield_time_ms.unwrap_or(DEFAULT_EXEC_YIELD_TIME_MS);
        let started = self
            .runtime
            .execute(
                runtime_request(request),
                runtime::ObserveMode::YieldAfter(Duration::from_millis(yield_time_ms)),
            )
            .await
            .map_err(|error| error.to_string())?;
        let cell_id = protocol_cell_id(&started.cell_id);
        let response_cell_id = cell_id.clone();
        let runtime = self.runtime.observer();
        let response = Box::pin(async move {
            let mut response = started
                .initial_event()
                .await
                .map_err(|error| error.to_string())
                .and_then(|event| runtime_response(&response_cell_id, event))?;
            attach_stored_keys(&runtime, &mut response).await;
            Ok(response)
        });
        Ok(StartedCell::from_result_future(cell_id, response))
    }

    /// Releasing an observer must drain an already-enqueued packet or leave it
    /// with the actor; dropping a cancellation-selected wait cannot do that.
    pub async fn wait_releasable(
        &self,
        request: WaitRequest,
        release: CancellationToken,
    ) -> Result<WaitOutcome, String> {
        let WaitRequest {
            cell_id,
            yield_time_ms,
            recovery,
        } = request;
        let terminal_only = recovery
            .as_ref()
            .is_some_and(|recovery| recovery.terminal_only);
        let runtime_cell_id = if terminal_only {
            // The wire keeps the old public ID so the receipt is returned with
            // its original generation. It is never sent to a live actor.
            let raw = cell_id
                .as_str()
                .split_once(':')
                .map_or(cell_id.as_str(), |(_, raw)| raw);
            runtime::CellId::new(raw)
        } else {
            runtime_cell_id(&cell_id)
        };
        let mut observation = if terminal_only {
            Err(runtime::Error::MissingCell(runtime_cell_id.clone()))
        } else {
            self.runtime
                .begin_observe_releasable(&runtime_cell_id, observe_mode_for_yield_time(yield_time_ms), release.clone())
                .await
        };
        if matches!(
            &observation,
            Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_))
        ) && let Some(recovery) = recovery
        {
            let restore = self.runtime.restore_existing_durable_state(&recovery.path);
            tokio::select! {
                biased;
                _ = release.cancelled() => return Err(runtime::REQUEST_CANCELLED.into()),
                restored = restore => restored.map_err(|error| error.to_string())?,
            }
            observation = if terminal_only {
                self.runtime
                    .recovered_terminal_observation(&runtime_cell_id, release)
                    .await
            } else {
                self.runtime
                    .begin_observe_releasable(&runtime_cell_id, observe_mode_for_yield_time(yield_time_ms), release)
                    .await
            };
        }
        match observation {
            Ok(pending_event) => {
                let mut outcome = wait_outcome(cell_id, pending_event.event().await)?;
                if let WaitOutcome::LiveCell(response) = &mut outcome {
                    attach_stored_keys(&self.runtime, response).await;
                }
                Ok(outcome)
            }
            Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_)) => {
                Ok(WaitOutcome::MissingCell(missing_cell_response(cell_id)))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    pub async fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> Result<WaitOutcome, String> {
        let cause = interrupt_cause.unwrap_or(CancellationCause::RuntimeShutdown);
        let result = self.runtime.terminate(&runtime_cell_id(&cell_id), cause).await;
        wait_outcome(cell_id, result)
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.runtime
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }
}

/// A finished cell tells what the store holds now, so that its owner can name the keys later.
async fn attach_stored_keys(runtime: &SessionRuntime<ProtocolDelegate>, response: &mut RuntimeResponse) {
    if let RuntimeResponse::Result { stored_keys, .. } = response {
        *stored_keys = Some(runtime.stored_keys().await);
    }
}

fn observe_mode_for_yield_time(yield_time_ms: u64) -> runtime::ObserveMode {
    if yield_time_ms == codex_code_mode_protocol::OWNER_HELD_STATE_CHANGE_YIELD_TIME_MS {
        runtime::ObserveMode::StateChange
    } else if yield_time_ms == codex_code_mode_protocol::OWNER_HELD_DECISION_YIELD_TIME_MS {
        runtime::ObserveMode::Decision
    } else {
        runtime::ObserveMode::YieldAfter(Duration::from_millis(yield_time_ms))
    }
}

struct ProtocolDelegate {
    delegate: Arc<dyn CodeModeSessionDelegate>,
}

impl runtime::SessionRuntimeDelegate for ProtocolDelegate {
    async fn invoke_tool(
        &self,
        invocation: runtime::NestedToolCall,
        cancellation: NestedCancellation,
    ) -> Result<JsonValue, String> {
        self.delegate
            .invoke_tool(
                CodeModeNestedToolCall {
                    cell_id: protocol_cell_id(&invocation.cell_id),
                    parent_tool_call_id: Some(invocation.parent_tool_call_id),
                    runtime_tool_call_id: invocation.runtime_tool_call_id,
                    causal_predecessors: invocation.causal_predecessors,
                    buffered_output_bytes: invocation.buffered_output_bytes,
                    tool_name: invocation.tool_name,
                    tool_kind: invocation.tool_kind,
                    input: invocation.input,
                    nested_deadline: invocation.nested_deadline,
                },
                cancellation,
            )
            .await
    }

    fn nested_parent_joined(
        &self,
        cell_id: &runtime::CellId,
        runtime_tool_call_id: &str,
        suspended_at: Instant,
        resumed_at: Instant,
    ) {
        self.delegate.nested_parent_joined(
            &protocol_cell_id(cell_id),
            runtime_tool_call_id,
            suspended_at,
            resumed_at,
        );
    }

    fn nested_parent_unavailable(&self, cell_id: &runtime::CellId, call: &str, reason: codex_code_mode_protocol::host::NestedParentGap) {
        self.delegate.nested_parent_unavailable(&protocol_cell_id(cell_id), call, reason);
    }

    fn cell_closed(&self, cell_id: &runtime::CellId) {
        self.delegate.cell_closed(&protocol_cell_id(cell_id));
    }
}
