//! Owns telling the client that a hook ran.

use codex_app_server_protocol_types::HookCompletedNotification;
use codex_app_server_protocol_types::HookStartedNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookStartedEvent;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;

pub(super) async fn publish_hook_started(
    event: HookStartedEvent,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = match HookStartedNotification::new(
        conversation_id.to_string(),
        event.turn_id,
        event.run,
    ) {
        Ok(notification) => notification,
        Err(error) => {
            tracing::warn!(target: "codex_app_server_handlers::bespoke_event_handling", %error, "not publishing invalid hook start");
            return;
        }
    };
    outgoing
        .send_server_notification(ServerNotification::HookStarted(notification))
        .await;
}

pub(super) async fn publish_hook_completed(
    event: HookCompletedEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    // The event's envelope is tied to its original turn, not to any
    // newer active turn in ThreadState.
    let turn_id = if event.run.scope == codex_protocol::protocol::HookScope::Turn {
        event
            .turn_id
            .filter(|turn_id| !turn_id.is_empty())
            .or_else(|| (!event_turn_id.is_empty()).then_some(event_turn_id))
    } else {
        event.turn_id
    };
    let mut notification = match HookCompletedNotification::new(
        conversation_id.to_string(),
        turn_id,
        event.run,
    ) {
        Ok(notification) => notification,
        Err(error) => {
            tracing::warn!(target: "codex_app_server_handlers::bespoke_event_handling", %error, "not publishing invalid hook completion");
            return;
        }
    };
    if notification.run.output_exceeds_inline_limit() {
        let artifact_path = match serde_json::to_vec(&notification.run) {
            Ok(bytes) => {
                match codex_hooks::retain_hook_completion_output(conversation_id, &bytes)
                    .await
                {
                    Ok(path) => Some(path),
                    Err(error) => {
                        tracing::warn!(
                            target: "codex_app_server_handlers::bespoke_event_handling",
                            thread_id = %conversation_id,
                            run_id = %notification.run.id,
                            error_kind = ?error.kind(),
                            os_error = ?error.raw_os_error(),
                            "could not retain hook completion for recovery"
                        );
                        None
                    }
                }
            }
            Err(error) => {
                tracing::warn!(target: "codex_app_server_handlers::bespoke_event_handling", %error, "could not serialize hook completion for recovery");
                None
            }
        };
        notification.run.omit_oversized_output(artifact_path);
    }
    outgoing
        .send_server_notification(ServerNotification::HookCompleted(notification))
        .await;
}
