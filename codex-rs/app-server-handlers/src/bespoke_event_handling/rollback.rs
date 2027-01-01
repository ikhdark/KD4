//! Owns the reply to a pending thread rollback.

use std::sync::Arc;
use std::time::Duration;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_types::ThreadRollbackResponse;
use codex_app_server_protocol_types::ThreadStatus;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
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

/// The client replaces its turns with the ones of the answer, so an empty list is no substitute.
fn rollback_view_unavailable(error: &impl std::fmt::Display) -> JSONRPCErrorError {
    let mut error = internal_error(format!(
        "rollback completed, but its history view is unavailable; do not repeat the rollback: {error}"
    ));
    error.data = Some(serde_json::json!({
        "reason": "rollbackCommitted",
        "rollbackCommitted": true,
        "retryable": false,
    }));
    error
}

/// `live_turns` are the retained turns as the listener knows them, for a stored history that
/// cannot be shown.
fn thread_rollback_response_from_stored_thread(
    stored_thread: codex_thread_store::StoredThread,
    session_id: String,
    config_snapshot: &ThreadConfigSnapshot,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
    live_turns: impl FnOnce() -> Option<Vec<Turn>>,
) -> std::result::Result<ThreadRollbackResponse, String> {
    let thread_id = stored_thread.thread_id;
    let (mut thread, history) =
        thread_from_stored_thread(stored_thread, config_snapshot.cwd());
    crate::request_processors::apply_live_subagent_model(&mut thread, config_snapshot);
    thread.session_id = session_id;
    let projected = match history {
        Some(history) => populate_thread_turns_from_history(&mut thread, &history.items)
            .map_err(|error| error.to_string()),
        None => Err(format!("thread {thread_id} did not include persisted history")),
    };
    if let Err(error) = projected {
        tracing::warn!(%thread_id, error, "answering a rollback with the listener's turns");
        thread.turns = live_turns().ok_or(error)?;
    }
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
        // The rollback is committed, so a failed read is worth another attempt.
        let mut pauses = [50, 200].map(Duration::from_millis).into_iter();
        let stored_thread = loop {
            let read = conversation
                .read_thread(
                    /*include_archived*/ true, /*include_history*/ true,
                )
                .await;
            match (read, pauses.next()) {
                (Ok(stored_thread), _) => break stored_thread,
                (Err(_), Some(pause)) => tokio::time::sleep(pause).await,
                (Err(err), None) => {
                    drop(thread_list_state_guard);
                    drop(delivery_key);
                    outgoing
                        .send_error(request_id.clone(), rollback_view_unavailable(&err))
                        .await;
                    return;
                }
            }
        };
        let live_turns = || {
            let state = thread_state.try_lock().ok()?;
            let page = state.resume_turns_snapshot(usize::MAX, SortDirection::Asc, TurnItemsView::Full)?;
            Some(page.turns)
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
            live_turns,
        ) {
            Ok(response) => response,
            Err(err) => {
                outgoing
                    .send_error(request_id.clone(), rollback_view_unavailable(&err))
                    .await;
                return;
            }
        };

        outgoing.send_response(request_id, response).await;
    }
}
