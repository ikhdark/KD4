//! Owns the paired start with completion events of an MCP resource call.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::items::McpToolCallError;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::function_call_output_content_items_to_text;
use codex_protocol::protocol::McpInvocation;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::boxed_tool_output;
use super::McpResourceToolOutput;
use crate::tools::handlers::refusals::settled_recovery_failure;

const MCP_RESOURCE_CALL_CANCELLED_MESSAGE: &str = "MCP resource call cancelled";

fn call_tool_result_from_content(content: &str, success: Option<bool>) -> CallToolResult {
    CallToolResult {
        content: vec![serde_json::json!({"type": "text", "text": content})],
        structured_content: None,
        is_error: success.map(|value| !value),
        meta: None,
    }
}

fn resource_call_item(id: String, invocation: McpInvocation) -> McpToolCallItem {
    let McpInvocation {
        server,
        tool,
        arguments,
    } = invocation;
    McpToolCallItem {
        id,
        server,
        tool,
        arguments: arguments.unwrap_or(Value::Null),
        connector_id: None,
        mcp_app_resource_uri: None,
        link_id: None,
        app_name: None,
        template_id: None,
        action_name: None,
        plugin_id: None,
        status: McpToolCallStatus::InProgress,
        result: None,
        error: None,
        duration: None,
    }
}

fn completed_resource_call(
    item: McpToolCallItem,
    duration: Duration,
    result: Result<CallToolResult, String>,
) -> TurnItem {
    let (status, result, error) = match result {
        Ok(result) if result.is_error.unwrap_or(false) => {
            (McpToolCallStatus::Failed, Some(result), None)
        }
        Ok(result) => (McpToolCallStatus::Completed, Some(result), None),
        Err(message) => (
            McpToolCallStatus::Failed,
            None,
            Some(McpToolCallError { message }),
        ),
    };
    TurnItem::McpToolCall(McpToolCallItem {
        status,
        result,
        error,
        duration: Some(duration),
        ..item
    })
}

pub(super) async fn execute_resource_call<F>(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    call_id: &str,
    invocation: McpInvocation,
    cancellation_token: CancellationToken,
    operation: F,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError>
where
    F: Future<Output = Result<McpResourceToolOutput, FunctionCallError>>,
{
    // Track the ordered pair in the session. Scheduling the task and filling
    // this one-slot handoff never wait for the rollout or live event channels.
    let (finished, completion) = tokio::sync::oneshot::channel();
    let event_session = Arc::clone(session);
    let event_turn = Arc::clone(turn);
    let event_call_id = call_id.to_owned();
    let start = Instant::now();
    session.terminal_tasks.spawn(async move {
        let item = resource_call_item(event_call_id, invocation);
        event_session
            .emit_turn_item_started(&event_turn, &TurnItem::McpToolCall(item.clone()))
            .await;
        let (duration, result) = completion.await.unwrap_or_else(|_| {
            (
                start.elapsed(),
                Err(MCP_RESOURCE_CALL_CANCELLED_MESSAGE.to_string()),
            )
        });
        let completed = completed_resource_call(item, duration, result);
        event_session.emit_turn_item_completed(&event_turn, completed).await;
    });

    tokio::pin!(operation);
    let result = if cancellation_token.is_cancelled() {
        // Do not poll the operation if cancellation precedes its first poll.
        Err(settled_recovery_failure(FunctionCallError::RespondToModel(
            MCP_RESOURCE_CALL_CANCELLED_MESSAGE.into(),
        )))
    } else {
        tokio::select! {
            biased;
            result = &mut operation => result,
            _ = cancellation_token.cancelled() => Err(FunctionCallError::RespondToModel(
                MCP_RESOURCE_CALL_CANCELLED_MESSAGE.to_string(),
            )),
        }
    };
    let duration = start.elapsed();
    let terminal_result = match result.as_ref() {
        Ok(output) => {
            let content = function_call_output_content_items_to_text(&output.visible.body)
                .unwrap_or_default();
            if output.visible.success == Some(false) {
                // Keep the legacy error half of the event contract for
                // all-server failure; the tool result still owns its artifact.
                Err(content)
            } else {
                Ok(call_tool_result_from_content(
                    &content,
                    output.visible.success,
                ))
            }
        }
        Err(err) => Err(err.to_string()),
    };
    if finished.send((duration, terminal_result)).is_err() {
        tracing::warn!(target: super::LOG_TARGET, %call_id, "MCP resource event task ended before completion was handed off");
    }

    result.map(boxed_tool_output)
}
