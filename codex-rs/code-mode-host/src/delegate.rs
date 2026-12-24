use std::sync::Arc;

use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeNestedToolCall;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::NotificationFuture;
use codex_code_mode_protocol::ToolInvocationFuture;
use codex_code_mode_protocol::host::DelegateRequest;
use codex_code_mode_protocol::host::DelegateResponse;
use codex_code_mode_protocol::host::SessionId;
use tokio_util::sync::CancellationToken;

use crate::peer::HostPeer;

pub(super) struct RemoteDelegate {
    session_id: SessionId,
    peer: Arc<HostPeer>,
}

impl RemoteDelegate {
    pub(super) fn new(session_id: SessionId, peer: Arc<HostPeer>) -> Self {
        Self { session_id, peer }
    }
}

impl CodeModeSessionDelegate for RemoteDelegate {
    fn invoke_tool<'a>(
        &'a self,
        invocation: CodeModeNestedToolCall,
        cancellation: NestedCancellation,
    ) -> ToolInvocationFuture<'a> {
        Box::pin(async move {
            let mut invocation: codex_code_mode_protocol::host::WireNestedToolCall = invocation.into();
            if !self.peer.causal_inputs { invocation.causal_predecessors = None; }
            match self
                .peer
                .call(
                    self.session_id.clone(),
                    DelegateRequest::InvokeTool {
                        invocation,
                    },
                    cancellation,
                )
                .await?
            {
                DelegateResponse::ToolResult { result } => Ok(result),
                DelegateResponse::NotificationDelivered {} => {
                    Err("code-mode client returned an invalid tool result".to_string())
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
            match self
                .peer
                .call(
                    self.session_id.clone(),
                    DelegateRequest::Notify {
                        call_id,
                        cell_id: cell_id.into(),
                        text,
                    },
                    NestedCancellation::new(cancellation_token),
                )
                .await?
            {
                DelegateResponse::NotificationDelivered {} => Ok(()),
                DelegateResponse::ToolResult { .. } => {
                    Err("code-mode client returned an invalid notification result".to_string())
                }
            }
        })
    }

    fn nested_parent_joined(
        &self,
        cell_id: &CellId,
        runtime_tool_call_id: &str,
        suspended_at: std::time::Instant,
        resumed_at: std::time::Instant,
    ) {
        if self.peer.nested_parent_join
            && let Some(observation) = codex_code_mode_protocol::host::WireNestedParentJoin::from_local(
                suspended_at, resumed_at,
            )
        {
            self.peer.send_optional_observation(
                codex_code_mode_protocol::host::HostToClient::NestedParentJoined {
                    session_id: self.session_id.clone(),
                    cell_id: cell_id.into(),
                    runtime_tool_call_id: runtime_tool_call_id.to_owned(),
                    observation,
                },
            );
        }
        else if self.peer.nested_parent_join {
            self.nested_parent_unavailable(cell_id, runtime_tool_call_id, codex_code_mode_protocol::host::NestedParentGap::TimingUnavailable);
        }
    }

    fn nested_parent_unavailable(&self, cell_id: &CellId, call: &str, reason: codex_code_mode_protocol::host::NestedParentGap) {
        if self.peer.nested_parent_gap {
            self.peer.send_optional_observation(
                codex_code_mode_protocol::host::HostToClient::NestedParentUnavailable {
                    session_id: self.session_id.clone(), cell_id: cell_id.into(),
                    runtime_tool_call_id: call.to_owned(), reason,
                },
            );
        }
    }

    fn cell_closed(&self, cell_id: &CellId) {
        self.peer
            .close_cell(self.session_id.clone(), cell_id.clone());
    }
}
