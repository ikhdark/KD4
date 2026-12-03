use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeNestedToolCall;
use codex_code_mode_protocol::CodeModeSession;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::CodeModeSessionProvider;
use codex_code_mode_protocol::CodeModeSessionProviderFuture;
use codex_code_mode_protocol::CodeModeSessionResultFuture;
use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::DEFAULT_EXEC_YIELD_TIME_MS;
use codex_code_mode_protocol::DEFAULT_TOOL_TIMEOUT_MS;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::ImageDetail;
use codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::NoopCodeModeSessionDelegate;
use codex_code_mode_protocol::RuntimeResponse;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use serde_json::Value as JsonValue;
use tokio_util::sync::CancellationToken;

use crate::session_runtime as runtime;
use crate::session_runtime::SessionRuntime;

/// Runs sessions on V8 in this process. The host serves its sessions with it;
/// Codex reaches it only through the host.
#[derive(Default)]
pub struct InProcessCodeModeSessionProvider;

impl CodeModeSessionProvider for InProcessCodeModeSessionProvider {
    fn create_session<'a>(
        &'a self,
        delegate: Arc<dyn CodeModeSessionDelegate>,
    ) -> CodeModeSessionProviderFuture<'a> {
        Box::pin(async move {
            let session: Arc<dyn CodeModeSession> =
                Arc::new(InProcessCodeModeSession::with_delegate(delegate));
            Ok(session)
        })
    }
}

pub struct InProcessCodeModeSession {
    runtime: SessionRuntime<ProtocolDelegate>,
}

impl InProcessCodeModeSession {
    pub fn new() -> Self {
        Self::with_delegate(Arc::new(NoopCodeModeSessionDelegate))
    }

    pub fn with_delegate(delegate: Arc<dyn CodeModeSessionDelegate>) -> Self {
        Self {
            runtime: SessionRuntime::new(Arc::new(ProtocolDelegate { delegate })),
        }
    }

    pub fn with_delegate_and_task_failure_handler(
        delegate: Arc<dyn CodeModeSessionDelegate>,
        task_failure_handler: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self {
            runtime: SessionRuntime::new_with_task_failure_handler(
                Arc::new(ProtocolDelegate { delegate }),
                Some(task_failure_handler),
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
        let response = Box::pin(async move {
            started
                .initial_event()
                .await
                .map_err(|error| error.to_string())
                .and_then(|event| runtime_response(&response_cell_id, event))
        });
        Ok(StartedCell::from_result_future(cell_id, response))
    }

    pub async fn wait(&self, request: WaitRequest) -> Result<WaitOutcome, String> {
        self.begin_wait(request, None).await.await
    }

    /// Releasing an observer must drain an already-enqueued packet or leave it
    /// with the actor; dropping a cancellation-selected wait cannot do that.
    pub async fn wait_releasable(
        &self,
        request: WaitRequest,
        release: CancellationToken,
    ) -> Result<WaitOutcome, String> {
        self.begin_wait(request, Some(release)).await.await
    }

    async fn begin_wait(
        &self,
        request: WaitRequest,
        release: Option<CancellationToken>,
    ) -> CodeModeSessionResultFuture<'static, WaitOutcome> {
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
            let restored = if let Some(release) = &release {
                tokio::select! {
                    biased;
                    _ = release.cancelled() => return Box::pin(async { Err("code-mode request cancelled".into()) }),
                    restored = restore => restored,
                }
            } else {
                restore.await
            };
            if let Err(error) = restored {
                return Box::pin(async move { Err(error.to_string()) });
            }
            observation = if terminal_only {
                self.runtime
                    .recovered_terminal_observation(&runtime_cell_id, release.clone())
                    .await
            } else {
                self.runtime
                    .begin_observe_releasable(&runtime_cell_id, observe_mode_for_yield_time(yield_time_ms), release.clone())
                    .await
            };
        }
        match observation {
            Ok(pending_event) => Box::pin(async move {
                match pending_event.event().await {
                    Ok(event) => Ok(WaitOutcome::LiveCell(runtime_response(&cell_id, event)?)),
                    Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_)) => {
                        Ok(WaitOutcome::MissingCell(missing_cell_response(cell_id)))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }),
            Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_)) => {
                missing_wait(cell_id)
            }
            Err(error) => Box::pin(async move { Err(error.to_string()) }),
        }
    }

    pub async fn terminate(&self, cell_id: CellId) -> Result<WaitOutcome, String> {
        self.terminate_with_interrupt_cause(cell_id, None).await
    }

    pub async fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> Result<WaitOutcome, String> {
        let cause = interrupt_cause.unwrap_or(CancellationCause::RuntimeShutdown);
        match self
            .runtime
            .terminate(&runtime_cell_id(&cell_id), cause)
            .await
        {
            Ok(event) => Ok(WaitOutcome::LiveCell(runtime_response(&cell_id, event)?)),
            Err(runtime::Error::MissingCell(_) | runtime::Error::ClosedCell(_)) => {
                Ok(WaitOutcome::MissingCell(missing_cell_response(cell_id)))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.runtime
            .shutdown()
            .await
            .map_err(|error| error.to_string())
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

impl Default for InProcessCodeModeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CodeModeSession for InProcessCodeModeSession {
    fn execute<'a>(
        &'a self,
        request: ExecuteRequest,
    ) -> CodeModeSessionResultFuture<'a, StartedCell> {
        Box::pin(InProcessCodeModeSession::execute(self, request))
    }

    fn wait<'a>(&'a self, request: WaitRequest) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(InProcessCodeModeSession::wait(self, request))
    }

    fn terminate<'a>(&'a self, cell_id: CellId) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(InProcessCodeModeSession::terminate(self, cell_id))
    }

    fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> CodeModeSessionResultFuture<'_, WaitOutcome> {
        Box::pin(InProcessCodeModeSession::terminate_with_interrupt_cause(
            self, cell_id, interrupt_cause,
        ))
    }

    fn shutdown<'a>(&'a self) -> CodeModeSessionResultFuture<'a, ()> {
        Box::pin(InProcessCodeModeSession::shutdown(self))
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
                    tool_name: codex_protocol::ToolName {
                        name: invocation.tool_name.name,
                        namespace: invocation.tool_name.namespace,
                    },
                    tool_kind: match invocation.tool_kind {
                        runtime::ToolKind::Function => CodeModeToolKind::Function,
                        runtime::ToolKind::Freeform => CodeModeToolKind::Freeform,
                    },
                    input: invocation.input,
                    nested_deadline: invocation.nested_deadline,
                },
                cancellation,
            )
            .await
    }

    async fn notify(
        &self,
        call_id: String,
        cell_id: runtime::CellId,
        text: String,
        cancellation_token: CancellationToken,
    ) -> Result<(), String> {
        self.delegate
            .notify(
                call_id,
                protocol_cell_id(&cell_id),
                text,
                cancellation_token,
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

    fn cell_closed(&self, cell_id: &runtime::CellId) {
        self.delegate.cell_closed(&protocol_cell_id(cell_id));
    }
}

fn runtime_request(request: ExecuteRequest) -> runtime::CreateCellRequest {
    let default_tool_timeout_ms = request
        .default_tool_timeout_ms
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_MS)
        .min(MAX_TOOL_TIMEOUT_MS);
    runtime::CreateCellRequest {
        state_path: request.state_path,
        tool_call_id: request.tool_call_id,
        enabled_tools: request.enabled_tools,
        source: request.source,
        default_tool_timeout_ms,
    }
}

fn runtime_cell_id(cell_id: &CellId) -> runtime::CellId {
    runtime::CellId::new(cell_id.as_str())
}

fn protocol_cell_id(cell_id: &runtime::CellId) -> CellId {
    CellId::new(cell_id.as_str().to_string())
}

fn runtime_response(
    cell_id: &CellId,
    event: runtime::CellEvent,
) -> Result<RuntimeResponse, String> {
    match event {
        runtime::CellEvent::Yielded { content_items } => Ok(RuntimeResponse::Yielded {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
        runtime::CellEvent::ExplicitYield { content_items } => Ok(RuntimeResponse::ExplicitYield {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
        runtime::CellEvent::Completed {
            content_items,
            error_text,
            output_loss,
        } => Ok(RuntimeResponse::Result {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
            error_text,
            output_loss,
        }),
        runtime::CellEvent::Terminated { content_items } => Ok(RuntimeResponse::Terminated {
            cell_id: cell_id.clone(),
            content_items: content_items.into_iter().map(output_item).collect(),
        }),
    }
}

fn output_item(item: runtime::OutputItem) -> FunctionCallOutputContentItem {
    match item {
        runtime::OutputItem::Text { text } => FunctionCallOutputContentItem::InputText { text },
        runtime::OutputItem::AttributedText { text, attribution } => {
            FunctionCallOutputContentItem::AttributedText {
                text,
                attribution: *attribution,
            }
        }
        runtime::OutputItem::Image { image_url, detail } => {
            FunctionCallOutputContentItem::InputImage {
                image_url,
                detail: detail.map(|detail| match detail {
                    runtime::ImageDetail::Auto => ImageDetail::Auto,
                    runtime::ImageDetail::Low => ImageDetail::Low,
                    runtime::ImageDetail::High => ImageDetail::High,
                    runtime::ImageDetail::Original => ImageDetail::Original,
                }),
            }
        }
    }
}

fn missing_cell_response(cell_id: CellId) -> RuntimeResponse {
    RuntimeResponse::Result {
        error_text: Some(serde_json::json!({
            "kind": "exec_result_unavailable", "cell_id": cell_id,
            "status": "unknown_cell", "terminal_state": "unknown", "recovery": null,
            "automatic_replay_allowed": false,
            "message": "No retained lifecycle evidence is available for this cell. It may be unknown, unstarted, or outside retention; absence does not prove completion or safe replay.",
        }).to_string()),
        output_loss: None,
        cell_id,
        content_items: Vec::new(),
    }
}

fn missing_wait(cell_id: CellId) -> CodeModeSessionResultFuture<'static, WaitOutcome> {
    Box::pin(async move { Ok(WaitOutcome::MissingCell(missing_cell_response(cell_id))) })
}
