//! Owns MCP server elicitation through the client.

use std::sync::Arc;

use codex_app_server_protocol_types::McpServerElicitationAction;
use codex_app_server_protocol_types::McpServerElicitationRequestParams;
use codex_app_server_protocol_types::McpServerElicitationRequestResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::protocol::Op;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::ClientRequestResult;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::outgoing_message::client_request_unavailable;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_state::resolve_server_request_on_thread_listener;
use crate::thread_status::ThreadWatchActiveGuard;
use crate::thread_status::ThreadWatchManager;

/// Service initialization forms through the same typed client request/response
/// mapping before a thread/listener exists. Dropping the operation retires its
/// outgoing callback; no provisional thread is exposed to turn/start.
pub(crate) async fn with_startup_mcp_elicitation<F: std::future::Future>(
    outgoing: Arc<crate::outgoing_message::OutgoingMessageSender>,
    connection_id: crate::outgoing_message::ConnectionId,
    future: F,
) -> F::Output {
    codex_mcp::StartupElicitationHandler::new(move |thread_id, request| {
        let outgoing = Arc::clone(&outgoing);
        async move {
            let cancel = || codex_rmcp_client::ElicitationResponse {
                action: codex_rmcp_client::ElicitationAction::Cancel,
                content: None,
                meta: None,
            };
            let response_mode = McpElicitationResponseMode::from(&request.request);
            let Ok(request_body) = request.request.try_into() else {
                return cancel();
            };
            let result = outgoing
                .send_request_to_connections_and_wait(
                    Some(&[connection_id]),
                    ServerRequestPayload::McpServerElicitationRequest(
                        McpServerElicitationRequestParams {
                            thread_id: thread_id.to_string(),
                            turn_id: None,
                            server_name: request.server_name,
                            request: request_body,
                        },
                    ),
                    Some(thread_id),
                )
                .await;
            let response = mcp_server_elicitation_response_from_client_result(result, response_mode)
                .unwrap_or(McpServerElicitationRequestResponse {
                    action: McpServerElicitationAction::Decline,
                    content: None,
                    meta: None,
                });
            let action = match response.action {
                McpServerElicitationAction::Accept => codex_rmcp_client::ElicitationAction::Accept,
                McpServerElicitationAction::Decline => {
                    codex_rmcp_client::ElicitationAction::Decline
                }
                McpServerElicitationAction::Cancel => codex_rmcp_client::ElicitationAction::Cancel,
            };
            let content = match action {
                codex_rmcp_client::ElicitationAction::Accept
                    if matches!(response_mode, McpElicitationResponseMode::OpenAiForm) =>
                {
                    Some(response.content.unwrap_or_else(|| serde_json::json!({})))
                }
                codex_rmcp_client::ElicitationAction::Accept => response.content,
                _ => None,
            };
            codex_rmcp_client::ElicitationResponse {
                action,
                content,
                meta: response.meta,
            }
        }
    })
    .scope(future)
    .await
}

fn elicitation_not_submitted(err: &impl std::fmt::Display) -> String {
    format!("failed to submit ResolveElicitation: {err}")
}

async fn on_mcp_server_elicitation_response(
    server_name: String,
    request_id: codex_protocol::mcp::RequestId,
    pending_request_id: Option<RequestId>,
    reply: Result<McpServerElicitationRequestResponse, ElicitationReplyFailure>,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    permission_guard: ThreadWatchActiveGuard,
) {
    finish_client_request(&thread_state, pending_request_id, permission_guard).await;

    let (response, failure) = match reply {
        Ok(response) => (response, None),
        Err(failure) => (
            McpServerElicitationRequestResponse {
                action: McpServerElicitationAction::Decline,
                content: None,
                meta: None,
            },
            Some(failure),
        ),
    };
    if let Err(err) = conversation
        .submit(Op::ResolveElicitation {
            server_name,
            request_id,
            decision: response.action.to_core(),
            content: response.content,
            meta: response.meta,
            failure,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", elicitation_not_submitted(&err));
    }
}

#[derive(Clone, Copy)]
enum McpElicitationResponseMode {
    ToolApproval,
    Form,
    Url,
    OpenAiForm,
}

impl From<&codex_protocol::approvals::ElicitationRequest> for McpElicitationResponseMode {
    fn from(request: &codex_protocol::approvals::ElicitationRequest) -> Self {
        use codex_protocol::approvals::ElicitationRequest;

        use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY;
        use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL;

        match request {
            ElicitationRequest::Form { meta: Some(meta), .. }
                if meta.get(APPROVAL_KIND_KEY).and_then(serde_json::Value::as_str)
                    == Some(APPROVAL_KIND_MCP_TOOL_CALL) =>
            {
                Self::ToolApproval
            }
            ElicitationRequest::Form { .. } => Self::Form,
            ElicitationRequest::Url { .. } => Self::Url,
            ElicitationRequest::OpenAiForm { .. } => Self::OpenAiForm,
        }
    }
}

impl McpElicitationResponseMode {
    fn validate_response(
        self,
        response: &McpServerElicitationRequestResponse,
    ) -> Result<(), &'static str> {
        if matches!(self, Self::OpenAiForm) {
            return Ok(());
        }
        if response.meta.as_ref().is_some_and(|meta| !meta.is_object()) {
            return Err("MCP elicitation _meta must be an object");
        }
        if matches!(self, Self::ToolApproval)
            && response.action == McpServerElicitationAction::Accept
            && !response
                .content
                .as_ref()
                .and_then(serde_json::Value::as_object)
                .is_some_and(serde_json::Map::is_empty)
        {
            return Err("MCP tool approval acceptance requires an empty form object");
        }
        if let Some(content) = &response.content {
            if matches!(self, Self::Url) {
                return Err("MCP URL elicitation responses cannot contain form content");
            }
            if !content.is_object() {
                return Err("MCP elicitation form content must be an object");
            }
        }
        Ok(())
    }
}

fn mcp_server_elicitation_response_from_client_result(
    response: std::result::Result<ClientRequestResult, oneshot::error::RecvError>,
    mode: McpElicitationResponseMode,
) -> Result<McpServerElicitationRequestResponse, ElicitationReplyFailure> {
    let reply = match response {
        Ok(Ok(value)) => serde_json::from_value::<McpServerElicitationRequestResponse>(value)
            .map_err(|_| "invalid response envelope")
            .and_then(|response| mode.validate_response(&response).map(|()| response))
            .map_err(|reason| {
                error!(target: "codex_app_server_handlers::bespoke_event_handling", reason, "invalid MCP server elicitation response from client");
                ElicitationReplyFailure::InvalidResponse
            }),
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => {
            Ok(McpServerElicitationRequestResponse {
                action: McpServerElicitationAction::Cancel,
                content: None,
                meta: None,
            })
        }
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "MCP elicitation request failed: {err:?}");
            Err(if client_request_unavailable(&err) {
                ElicitationReplyFailure::ClientUnavailable
            } else {
                ElicitationReplyFailure::InvalidResponse
            })
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "MCP elicitation response channel closed: {err:?}");
            Err(ElicitationReplyFailure::MissingResponse)
        }
    };
    if matches!(mode, McpElicitationResponseMode::ToolApproval) {
        reply
    } else {
        // Server-initiated forms and install suggestions still receive the
        // normal MCP denial response for a failed client interaction.
        Ok(reply.unwrap_or(McpServerElicitationRequestResponse {
            action: McpServerElicitationAction::Decline,
            content: None,
            meta: None,
        }))
    }
}

pub(in crate::bespoke_event_handling) async fn request_elicitation(
    request: ElicitationRequestEvent,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_state: Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let lifetime = conversation.mcp_elicitation_lifetime(&request.server_name, &request.id);
    if lifetime.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return;
    }
    let permission_guard = thread_watch_manager
        .note_permission_requested(&conversation_id.to_string())
        .await;
    let turn_id = match request.turn_id.clone() {
        Some(turn_id) => Some(turn_id),
        None => {
            let state = thread_state.lock().await;
            state.active_turn_id().map(str::to_owned)
        }
    };
    let server_name = request.server_name.clone();
    let response_mode = McpElicitationResponseMode::from(&request.request);
    let request_body = match request.request.try_into() {
        Ok(request_body) => request_body,
        Err(err) => {
            error!(
                target: "codex_app_server_handlers::bespoke_event_handling",
                error = %err,
                server_name,
                request_id = ?request.id,
                "failed to parse typed MCP elicitation schema"
            );
            if let Err(err) = conversation
                .submit(Op::ResolveElicitation {
                    server_name: request.server_name,
                    request_id: request.id,
                    decision: codex_protocol::approvals::ElicitationAction::Cancel,
                    content: None,
                    meta: None,
                    failure: None,
                })
                .await
            {
                error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", elicitation_not_submitted(&err));
            }
            return;
        }
    };
    let params = McpServerElicitationRequestParams {
        thread_id: conversation_id.to_string(),
        turn_id,
        server_name: request.server_name.clone(),
        request: request_body,
    };
    let (pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::McpServerElicitationRequest(params))
        .await;
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            () = async {
                match lifetime {
                    Some(lifetime) => lifetime.cancelled().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(pending_request_id) = pending_request_id {
                    outgoing.cancel_request_sync(&pending_request_id);
                    if let Err(error) = resolve_server_request_on_thread_listener(
                        &thread_state,
                        pending_request_id,
                    ).await {
                        error!(target: "codex_app_server_handlers::bespoke_event_handling", ?error, "failed to retire a cancelled MCP elicitation");
                    }
                }
                return;
            }
            result = rx => result,
        };
        let response =
            mcp_server_elicitation_response_from_client_result(result, response_mode);
        on_mcp_server_elicitation_response(
            request.server_name,
            request.id,
            pending_request_id,
            response,
            conversation,
            thread_state,
            permission_guard,
        )
        .await;
    });
}
