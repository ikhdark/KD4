//! Owns where a core error goes: the settings update or rollback it refuses, or the turn it fails.

use std::sync::Arc;

use codex_app_server_protocol_projection::turn_error_from_event;
use codex_app_server_protocol_types::CodexErrorInfo as V2CodexErrorInfo;
use codex_app_server_protocol_types::ErrorNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadSettingsUpdateRejectedNotification;
use codex_app_server_protocol_types::TurnError;
use codex_protocol::ThreadId;
use codex_protocol::protocol::CodexErrorInfo as CoreCodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::StreamErrorEvent;
use tokio::sync::Mutex;

use crate::bespoke_event_handling::rollback::handle_thread_rollback_failed;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchManager;

pub(super) async fn report_error(
    ev: ErrorEvent,
    event_turn_id: &str,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let settings_update = thread_state
        .lock()
        .await
        .take_thread_settings_update(event_turn_id);
    if let Some((connection_id, update_id)) = settings_update {
        outgoing
            .send_experimental_notification_to_subscriber(
                connection_id,
                ServerNotification::ThreadSettingsUpdateRejected(
                    ThreadSettingsUpdateRejectedNotification {
                        thread_id: conversation_id.to_string(),
                        update_id,
                        message: ev.message,
                    },
                ),
            )
            .await;
        return;
    }
    // If this error belongs to an in-flight `thread/rollback` request, fail that request
    // (and clear pending state) so subsequent rollbacks are unblocked.
    //
    // Don't send a notification for this error.
    if matches!(
        &ev.codex_error_info,
        Some(CoreCodexErrorInfo::ThreadRollbackFailed)
    ) {
        return handle_thread_rollback_failed(
            ev.message,
            thread_state,
            outgoing,
        )
        .await;
    };

    if !ev.affects_turn_status() {
        return;
    }
    if thread_state
        .lock()
        .await
        .is_current_summary_turn(event_turn_id)
    {
        thread_watch_manager
            .note_system_error(&conversation_id.to_string())
            .await;
    }

    handle_error_notification(
        conversation_id,
        event_turn_id,
        turn_error_from_event(ev),
        outgoing,
        thread_state,
    )
    .await;
}

pub(super) async fn report_stream_error(
    ev: StreamErrorEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    // We don't need to update the turn summary store for stream errors as they are intermediate error states for retries,
    // but we notify the client.
    let turn_error = TurnError {
        message: ev.message,
        replay_disposition: None,
        codex_error_info: ev.codex_error_info.map(V2CodexErrorInfo::from),
        additional_details: ev.additional_details,
    };
    outgoing
        .send_server_notification(ServerNotification::Error(ErrorNotification {
            error: turn_error,
            will_retry: true,
            thread_id: conversation_id.to_string(),
            turn_id: event_turn_id,
        }))
        .await;
}

async fn handle_error(turn_id: &str, error: TurnError, thread_state: &Arc<Mutex<ThreadState>>) {
    let mut state = thread_state.lock().await;
    if let Some(summary) = state.turn_summary_for_mut(turn_id) {
        summary.last_error = Some(error);
    }
}

async fn handle_error_notification(
    conversation_id: ThreadId,
    event_turn_id: &str,
    error: TurnError,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
) {
    handle_error(event_turn_id, error.clone(), thread_state).await;
    outgoing
        .send_server_notification(ServerNotification::Error(ErrorNotification {
            error,
            will_retry: false,
            thread_id: conversation_id.to_string(),
            turn_id: event_turn_id.to_string(),
        }))
        .await;
}
