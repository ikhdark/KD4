//! Owns the reply to a pending thread rollback.

use std::sync::Arc;

use codex_app_server_protocol_types::ThreadRollbackResponse;
use codex_app_server_protocol_types::ThreadStatus;
use codex_core::CodexThread;
use codex_core::ThreadConfigSnapshot;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use tokio::sync::Mutex;

use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::request_processors::ThreadListState;
use crate::request_processors::normalize_thread_turns_status;
use crate::request_processors::populate_thread_turns_from_history;
use crate::request_processors::thread_from_stored_thread;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchManager;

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

fn thread_rollback_response_from_stored_thread(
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

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Rollback responses hold the thread-list mutation permit while capturing a coherent thread view"
)]
pub(in crate::bespoke_event_handling) async fn answer_rollback(
    conversation_id: ThreadId,
    conversation: &CodexThread,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Mutex<ThreadState>,
    thread_watch_manager: &ThreadWatchManager,
    thread_list_state_permit: &ThreadListState,
) {
    let pending = {
        let mut state = thread_state.lock().await;
        state.take_pending_rollback()
    };

    if let Some(request_id) = pending {
        let delivery_key = thread_list_state_permit
            .acquire_thread_delivery_key(conversation_id)
            .await;
        let thread_list_state_guard = thread_list_state_permit.acquire().await;
        let config_snapshot = conversation.config_snapshot().await;
        let stored_thread = match conversation
            .read_thread(
                /*include_archived*/ true, /*include_history*/ true,
            )
            .await
        {
            Ok(stored_thread) => stored_thread,
            Err(err) => {
                drop(thread_list_state_guard);
                drop(delivery_key);
                outgoing
                    .send_error(
                        request_id.clone(),
                        internal_error(format!(
                            "failed to read thread {conversation_id} after rollback: {err}"
                        )),
                    )
                    .await;
                return;
            }
        };
        let loaded_status = thread_watch_manager
            .loaded_status_for_thread(&conversation_id.to_string())
            .await;
        // This immutable view is coherent now. Projection and transport
        // backpressure must not hold up other thread-list consumers.
        drop(thread_list_state_guard);
        drop(delivery_key);
        // Core rejects rollback with an active turn, but admits newer
        // work once the durable commit releases its task-start permit.
        let live_turn_id = if matches!(conversation.agent_status().await, AgentStatus::Running) {
            conversation.active_turn_id().await
        } else {
            None
        };
        let response = match thread_rollback_response_from_stored_thread(
            stored_thread,
            conversation.session_configured().session_id.to_string(),
            &config_snapshot,
            loaded_status,
            live_turn_id.as_deref(),
        ) {
            Ok(response) => response,
            Err(err) => {
                outgoing
                    .send_error(request_id.clone(), internal_error(err))
                    .await;
                return;
            }
        };

        outgoing.send_response(request_id, response).await;
    }
}
