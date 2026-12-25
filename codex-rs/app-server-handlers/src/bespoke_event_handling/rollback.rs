//! Owns the reply to a pending thread rollback.

use std::sync::Arc;

use codex_app_server_protocol_types::ThreadRollbackResponse;
use codex_app_server_protocol_types::ThreadStatus;
use codex_core::ThreadConfigSnapshot;
use codex_protocol::ThreadId;
use tokio::sync::Mutex;

use crate::error_code::invalid_request;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::request_processors::normalize_thread_turns_status;
use crate::request_processors::populate_thread_turns_from_history;
use crate::request_processors::thread_from_stored_thread;
use crate::thread_state::ThreadState;

pub(in crate::bespoke_event_handling) async fn handle_thread_rollback_failed(
    _conversation_id: ThreadId,
    message: String,
    thread_state: &Arc<Mutex<ThreadState>>,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let pending_rollback = thread_state.lock().await.take_pending_rollback();

    if let Some(request_id) = pending_rollback {
        outgoing
            .send_error(request_id, invalid_request(message))
            .await;
    }
}

pub(in crate::bespoke_event_handling) fn thread_rollback_response_from_stored_thread(
    stored_thread: codex_thread_store::StoredThread,
    session_id: String,
    config_snapshot: &ThreadConfigSnapshot,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
) -> std::result::Result<ThreadRollbackResponse, String> {
    let thread_id = stored_thread.thread_id;
    let (mut thread, history) =
        thread_from_stored_thread(stored_thread, config_snapshot.cwd());
    crate::request_processors::apply_live_subagent_model(&mut thread, config_snapshot);
    thread.session_id = session_id;
    let Some(history) = history else {
        return Err(format!(
            "thread {thread_id} did not include persisted history after rollback"
        ));
    };
    populate_thread_turns_from_history(&mut thread, &history.items, /*active_turn*/ None)
        .map_err(|error| format!("rollback completed, but its history view is unavailable; do not repeat the rollback: {error}"))?;
    normalize_thread_turns_status(&mut thread.turns, live_turn_id);
    thread.status = loaded_status;
    Ok(ThreadRollbackResponse { thread })
}
