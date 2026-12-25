//! Owns announcing thread settings that core applied.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadSettingsUpdatedNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use tokio::sync::Mutex;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::request_processors::thread_settings_from_core_snapshot;
use crate::thread_state::ThreadState;

pub(super) async fn publish_applied_settings(
    thread_settings_event: ThreadSettingsAppliedEvent,
    event_turn_id: &str,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Mutex<ThreadState>,
) {
    let thread_settings =
        thread_settings_from_core_snapshot(thread_settings_event.thread_settings);
    let (changed, settings_update) = {
        let mut state = thread_state.lock().await;
        (
            state.note_thread_settings(thread_settings.clone()),
            state.take_thread_settings_update(event_turn_id),
        )
    };
    let notification = ThreadSettingsUpdatedNotification {
        thread_id: conversation_id.to_string(),
        thread_settings,
        update_id: None,
    };
    if changed {
        outgoing
            .send_server_notification(ServerNotification::ThreadSettingsUpdated(
                notification.clone(),
            ))
            .await;
    }
    if let Some((connection_id, update_id)) = settings_update {
        outgoing
            .send_experimental_notification_to_subscriber(
                connection_id,
                ServerNotification::ThreadSettingsUpdated(ThreadSettingsUpdatedNotification {
                    update_id: Some(update_id),
                    ..notification
                }),
            )
            .await;
    }
}
