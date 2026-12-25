//! Owns announcing that a turn started.

use codex_app_server_protocol_projection::turn_start_acknowledgment;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStartedNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::TurnStartedEvent;
use tokio::sync::Mutex;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchManager;

pub(super) async fn announce_turn_started(
    payload: TurnStartedEvent,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Mutex<ThreadState>,
    thread_watch_manager: &ThreadWatchManager,
) {
    // While not technically necessary as it was already done on TurnComplete, be extra cautios and abort any pending server requests.
    outgoing.abort_pending_server_requests().await;
    thread_watch_manager
        .note_turn_started(&conversation_id.to_string())
        .await;
    let turn = {
        let state = thread_state.lock().await;
        let mut turn = state.active_turn_snapshot().unwrap_or_else(|| Turn {
            started_at: payload.started_at,
            ..turn_start_acknowledgment(payload.turn_id)
        });
        turn.items.clear();
        turn.items_view = TurnItemsView::NotLoaded;
        turn
    };
    let notification = TurnStartedNotification {
        thread_id: conversation_id.to_string(),
        turn,
    };
    outgoing
        .send_server_notification(ServerNotification::TurnStarted(notification))
        .await;
}
