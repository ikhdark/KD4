//! Translate between exec's noninteractive policy and the in-process app-server protocol.

use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessServerEvent;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::McpServerElicitationAction;
use codex_app_server_protocol::McpServerElicitationRequestResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadItem as AppServerThreadItem;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use serde_json::Value;
use tracing::warn;

use crate::event_processor;
use crate::recovery::should_backfill_turn_completed_items;

pub(super) struct RequestIdSequencer {
    next: i64,
}

impl RequestIdSequencer {
    pub(super) fn new() -> Self {
        Self { next: 1 }
    }

    pub(super) fn next(&mut self) -> RequestId {
        let id = self.next;
        self.next += 1;
        RequestId::from(id)
    }
}

/// Start/resume can require client input before returning. Service requests with
/// exec's existing noninteractive policy; retain all notifications for the normal loop.
pub(super) async fn send_bootstrap_request_with_response<T: serde::de::DeserializeOwned>(
    client: &mut InProcessAppServerClient,
    events: &mut std::collections::VecDeque<InProcessServerEvent>,
    request: ClientRequest,
    method: &str,
) -> Result<T, String> {
    let handle = client.request_handle();
    let pending = handle.request_typed::<T>(request);
    tokio::pin!(pending);
    loop {
        tokio::select! {
            result = &mut pending => return result.map_err(|error| format!("{method}: {error}")),
            event = client.next_event() => match event {
                Some(InProcessServerEvent::ServerRequest(request)) => {
                    let mut error_seen = false;
                    handle_server_request(client, request, &mut error_seen).await;
                    if error_seen { return Err(format!("{method}: startup client request failed")); }
                }
                Some(event) => events.push_back(event),
                None => return Err(format!("{method}: app-server event stream closed during initialization")),
            },
        }
    }
}

pub(super) async fn send_request_with_response<T>(
    client: &InProcessAppServerClient,
    request: ClientRequest,
    method: &str,
) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    client.request_typed(request).await.map_err(|err| {
        if method.is_empty() {
            err.to_string()
        } else {
            format!("{method}: {err}")
        }
    })
}

pub(super) fn lagged_event_warning_message(skipped: usize) -> String {
    format!("in-process app-server event stream lagged; dropped {skipped} events")
}

pub(super) fn should_process_notification(
    notification: &ServerNotification,
    thread_id: &str,
    turn_id: &str,
) -> bool {
    match notification {
        ServerNotification::ConfigWarning(_) | ServerNotification::DeprecationNotice(_) => true,
        // TODO(anp) resolve duplicate startup warnings
        ServerNotification::Warning(notification) => notification
            .thread_id
            .as_deref()
            .is_none_or(|candidate| candidate == thread_id),
        ServerNotification::Error(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::HookCompleted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::HookStarted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::ItemCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ItemStarted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::AgentMessageDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::CommandExecutionOutputDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::McpToolCallProgress(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelRerouted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelVerification(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ThreadTokenUsageUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        ServerNotification::TurnDiffUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnPlanUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnStarted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        _ => false,
    }
}

pub(super) async fn prepare_server_notification(
    thread_id: &str,
    turn_id: &str,
    streamed_final_message_seen: bool,
    notification: &mut ServerNotification,
    recover_items: impl AsyncFnOnce(&TurnCompletedNotification)
        -> Result<Vec<AppServerThreadItem>, String>,
) -> Result<bool, String> {
    // Filter before opening history: attached agents' completions are not ours to recover.
    if !should_process_notification(notification, thread_id, turn_id) {
        return Ok(false);
    }
    if !should_backfill_turn_completed_items(notification) {
        return Ok(true);
    }
    let ServerNotification::TurnCompleted(payload) = notification else {
        return Ok(true);
    };
    // Terminal notifications can survive queue pressure that drops item completions.
    match recover_items(payload).await {
        Ok(items) => payload.turn.items = items,
        Err(error) => {
            let message = format!("failed to recover completed turn output: {error}");
            if payload.turn.status == codex_app_server_protocol::TurnStatus::Completed
                && event_processor::authoritative_final_message(payload).is_none()
                && !streamed_final_message_seen
            {
                return Err(message);
            }
            // Missing tool reconciliation must not invalidate an authoritative final result.
            warn!(target: crate::EXEC_LOG_TARGET, "{message}");
        }
    }
    Ok(true)
}

fn canceled_mcp_server_elicitation_response() -> Result<Value, String> {
    serde_json::to_value(McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Cancel,
        content: None,
        meta: None,
    })
    .map_err(|err| format!("failed to encode mcp elicitation response: {err}"))
}

pub(super) async fn request_shutdown(
    client: &InProcessAppServerClient,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
) -> Result<(), String> {
    let request = ClientRequest::ThreadUnsubscribe {
        request_id: request_ids.next(),
        params: ThreadUnsubscribeParams {
            thread_id: thread_id.to_string(),
        },
    };
    send_request_with_response::<ThreadUnsubscribeResponse>(client, request, "thread/unsubscribe")
        .await
        .map(|_| ())
}

async fn resolve_server_request(
    client: &InProcessAppServerClient,
    request_id: RequestId,
    value: serde_json::Value,
    method: &str,
) -> Result<(), String> {
    client
        .resolve_server_request(request_id, value)
        .await
        .map_err(|err| format!("failed to resolve `{method}` server request: {err}"))
}

async fn reject_server_request(
    client: &InProcessAppServerClient,
    request_id: RequestId,
    method: &str,
    reason: String,
) -> Result<(), String> {
    client
        .reject_server_request(
            request_id,
            JSONRPCErrorError {
                code: -32000,
                message: reason,
                data: None,
            },
        )
        .await
        .map_err(|err| format!("failed to reject `{method}` server request: {err}"))
}

pub(super) async fn handle_server_request(
    client: &InProcessAppServerClient,
    request: ServerRequest,
    error_seen: &mut bool,
) {
    let handle_result = match request {
        ServerRequest::McpServerElicitationRequest { request_id, .. } => {
            // Exec auto-cancels elicitation instead of surfacing it
            // interactively. Preserve that behavior for attached subagent
            // threads too so we do not turn a cancel into a decline/error.
            match canceled_mcp_server_elicitation_response() {
                Ok(value) => {
                    resolve_server_request(
                        client,
                        request_id,
                        value,
                        "mcpServer/elicitation/request",
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        }
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/commandExecution/requestApproval",
                format!(
                    "command execution approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/fileChange/requestApproval",
                format!(
                    "file change approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::ToolRequestUserInput { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/tool/requestUserInput",
                format!(
                    "request_user_input is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::DynamicToolCall { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/tool/call",
                format!(
                    "dynamic tool calls are not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::AttestationGenerate { request_id, .. } => {
            reject_server_request(
                client,
                request_id,
                "attestation/generate",
                "attestation generation is not supported in exec mode".to_string(),
            )
            .await
        }
        ServerRequest::PermissionsRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/permissions/requestApproval",
                format!(
                    "permissions approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
    };

    if let Err(err) = handle_result {
        *error_seen = true;
        warn!(target: crate::EXEC_LOG_TARGET, "{err}");
    }
}
