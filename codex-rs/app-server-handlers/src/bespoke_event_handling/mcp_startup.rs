//! Owns reporting MCP server startup to the client.

use codex_app_server_protocol_types::McpServerStartupCompletedNotification;
use codex_app_server_protocol_types::McpServerStartupFailure;
use codex_app_server_protocol_types::McpServerStartupState;
use codex_app_server_protocol_types::McpServerStatusUpdatedNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::McpStartupCompleteEvent;
use codex_protocol::protocol::McpStartupUpdateEvent;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;

pub(super) async fn publish_mcp_startup_update(
    update: McpStartupUpdateEvent,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let (status, error) = match update.status {
        codex_protocol::protocol::McpStartupStatus::Starting => {
            (McpServerStartupState::Starting, None)
        }
        codex_protocol::protocol::McpStartupStatus::Ready => {
            (McpServerStartupState::Ready, None)
        }
        codex_protocol::protocol::McpStartupStatus::Failed { error, .. } => {
            (McpServerStartupState::Failed, Some(error))
        }
        codex_protocol::protocol::McpStartupStatus::Cancelled => {
            (McpServerStartupState::Cancelled, None)
        }
    };
    let notification = McpServerStatusUpdatedNotification {
        thread_id: Some(conversation_id.to_string()),
        startup_attempt_id: update.startup_attempt_id,
        refresh_id: update.refresh_id,
        name: update.server,
        status,
        error,
    };
    outgoing
        .send_server_notification(ServerNotification::McpServerStatusUpdated(notification))
        .await;
}

pub(super) async fn publish_mcp_startup_complete(
    completed: McpStartupCompleteEvent,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = McpServerStartupCompletedNotification {
        thread_id: Some(conversation_id.to_string()),
        startup_attempt_id: completed.startup_attempt_id,
        refresh_id: completed.refresh_id,
        ready: completed.ready,
        failed: completed
            .failed
            .into_iter()
            .map(|failure| McpServerStartupFailure {
                server: failure.server,
                error: failure.error,
            })
            .collect(),
        cancelled: completed.cancelled,
    };
    outgoing
        .send_server_notification(ServerNotification::McpServerStartupCompleted(
            notification,
        ))
        .await;
}
