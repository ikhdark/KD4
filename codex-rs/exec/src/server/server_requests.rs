//! Owns how exec answers requests from the server when no user is present.

use codex_app_server::in_process::InProcessClientHandle;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::McpServerElicitationAction;
use codex_app_server_protocol_types::McpServerElicitationRequestResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequest;
use serde_json::Value;
use tracing::warn;

fn canceled_mcp_server_elicitation_response() -> Result<Value, String> {
    serde_json::to_value(McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Cancel,
        content: None,
        meta: None,
    })
    .map_err(|err| format!("failed to encode mcp elicitation response: {err}"))
}

async fn resolve_server_request(
    client: &InProcessClientHandle,
    request_id: RequestId,
    value: serde_json::Value,
    method: &str,
) -> Result<(), String> {
    client
        .sender()
        .respond_to_server_request(request_id, value)
        .await
        .map_err(|err| format!("failed to resolve `{method}` server request: {err}"))
}

async fn reject_server_request(
    client: &InProcessClientHandle,
    request_id: RequestId,
    method: &str,
    reason: String,
) -> Result<(), String> {
    client
        .sender()
        .fail_server_request(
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

pub(crate) async fn handle_server_request(
    client: &InProcessClientHandle,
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
