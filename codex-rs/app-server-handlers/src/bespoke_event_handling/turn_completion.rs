//! Owns settling a turn that ended.

use std::sync::Arc;

use codex_app_server_protocol_projection::turn_completion_outcome;
use codex_app_server_protocol_projection::turn_error_from_event;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnCompletedNotification;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnInterruptResponse;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::TurnTiming;
use codex_protocol::ThreadId;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use tokio::sync::Mutex;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::ThreadState;
use crate::thread_state::TurnSummary;
use crate::thread_status::ThreadWatchManager;

struct TurnCompletionMetadata {
    status: TurnStatus,
    error: Option<TurnError>,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    timing: Option<Arc<TurnTiming>>,
    surfaced_result: Option<codex_protocol::protocol::SurfacedToolResult>,
    origin_connection_id: Option<crate::outgoing_message::ConnectionId>,
    end_inheritors: Vec<crate::outgoing_message::ConnectionId>,
}

async fn emit_turn_completed_with_status(
    conversation_id: ThreadId,
    event_turn_id: String,
    turn_completion_metadata: TurnCompletionMetadata,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let origin_connection_id = turn_completion_metadata.origin_connection_id;
    let turn = Turn {
        id: event_turn_id,
        items: vec![],
        items_view: TurnItemsView::NotLoaded,
        error: turn_completion_metadata.error,
        status: turn_completion_metadata.status,
        started_at: turn_completion_metadata.started_at,
        completed_at: turn_completion_metadata.completed_at,
        duration_ms: turn_completion_metadata.duration_ms,
        // Terminal notification metadata belongs on the envelope. History
        // and standalone turn responses still carry it on their Turn.
        timing: None,
        surfaced_result: None,
    };
    let notification = TurnCompletedNotification {
        thread_id: conversation_id.to_string(),
        timing: turn_completion_metadata.timing,
        surfaced_result: turn_completion_metadata.surfaced_result,
        turn,
    };
    outgoing
        .send_server_notification_with_receipts(
            ServerNotification::TurnCompleted(notification),
            origin_connection_id,
            &turn_completion_metadata.end_inheritors,
        )
        .await;
}

async fn find_and_remove_turn_summary(
    turn_id: &str,
    thread_state: &Arc<Mutex<ThreadState>>,
) -> TurnSummary {
    let mut state = thread_state.lock().await;
    state.take_turn_summary(turn_id)
}

async fn handle_turn_complete(
    conversation_id: ThreadId,
    event_turn_id: String,
    turn_complete_event: TurnCompleteEvent,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
) {
    let turn_summary = find_and_remove_turn_summary(&event_turn_id, thread_state).await;

    let (status, error) = turn_completion_outcome(
        turn_complete_event.error.map(turn_error_from_event),
        turn_summary.last_error,
    );

    emit_turn_completed_with_status(
        conversation_id,
        event_turn_id,
        TurnCompletionMetadata {
            status,
            error,
            started_at: turn_summary.started_at,
            completed_at: turn_complete_event.completed_at,
            duration_ms: turn_complete_event.duration_ms,
            timing: turn_complete_event.timing,
            surfaced_result: turn_complete_event.surfaced_result,
            origin_connection_id: turn_summary.origin_connection_id,
            end_inheritors: turn_summary.end_inheritors,
        },
        outgoing,
    )
    .await
}

async fn handle_turn_interrupted(
    conversation_id: ThreadId,
    event_turn_id: String,
    turn_aborted_event: TurnAbortedEvent,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
) {
    let turn_summary = find_and_remove_turn_summary(&event_turn_id, thread_state).await;
    let status = codex_app_server_protocol_projection::turn_abort_status(&turn_aborted_event.reason);
    let error = if status == TurnStatus::Failed {
        turn_summary.last_error
    } else {
        None
    };

    emit_turn_completed_with_status(
        conversation_id,
        event_turn_id,
        TurnCompletionMetadata {
            status,
            error,
            started_at: turn_summary.started_at,
            completed_at: turn_aborted_event.completed_at,
            duration_ms: turn_aborted_event.duration_ms,
            timing: turn_aborted_event.timing,
            surfaced_result: None,
            origin_connection_id: turn_summary.origin_connection_id,
            end_inheritors: turn_summary.end_inheritors,
        },
        outgoing,
    )
    .await
}

async fn respond_to_pending_interrupts(
    thread_state: &Arc<Mutex<ThreadState>>,
    outgoing: &ThreadScopedOutgoingMessageSender,
    turn_id: &str,
    queue_pause_error: Option<&JSONRPCErrorError>,
) {
    let pending = {
        let mut state = thread_state.lock().await;
        state.take_pending_interrupts(turn_id)
    };

    let deadline = tokio::time::Instant::now() + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
    for request_id in pending {
        if let Some(error) = queue_pause_error {
            outgoing.send_error_before(request_id, error.clone(), deadline).await;
            continue;
        }
        if codex_protocol::timing::observations::runtime_async_enabled() {
            let _ = codex_protocol::timing::observations::enqueue_runtime("cancel_ack_ready", "", turn_id, turn_id,
                serde_json::json!({"connection_id":request_id.connection_id.0,
                    "request_id":request_id.request_id,
                    "boundary":"terminal_side_effects_before_bounded_response"}));
        }
        outgoing
            .send_response_before(request_id, TurnInterruptResponse {}, deadline)
            .await;
    }
}

pub(in crate::bespoke_event_handling) async fn settle_completed_turn(
    turn_complete_event: TurnCompleteEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    queue_pause_error: Option<&JSONRPCErrorError>,
) {
    let (is_current, turn_failed) = {
        let state = thread_state.lock().await;
        (
            state.is_current_summary_turn(&event_turn_id),
            turn_complete_event.error.is_some()
                || state
                    .turn_summary_for(&event_turn_id)
                    .is_some_and(|summary| summary.last_error.is_some()),
        )
    };
    if is_current {
        outgoing.abort_pending_server_requests().await;
    }
    respond_to_pending_interrupts(
        thread_state,
        outgoing,
        &event_turn_id,
        queue_pause_error,
    )
    .await;
    handle_turn_complete(
        conversation_id,
        event_turn_id,
        turn_complete_event,
        outgoing,
        thread_state,
    )
    .await;
    // Zero running turns now implies terminal dispatch has registered
    // its physical-write receipts. Host shutdown settles those before
    // closing established transports.
    if is_current {
        thread_watch_manager
            .note_turn_completed(&conversation_id.to_string(), turn_failed)
            .await;
    }
}

/// If this is a TurnAborted, reply to any pending interrupt requests.
pub(in crate::bespoke_event_handling) async fn settle_aborted_turn(
    turn_aborted_event: TurnAbortedEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    queue_pause_error: Option<&JSONRPCErrorError>,
) {
    let is_current = thread_state
        .lock()
        .await
        .is_current_summary_turn(&event_turn_id);
    let reason = turn_aborted_event.reason.clone();
    if is_current {
        outgoing.abort_pending_server_requests().await;
    }
    respond_to_pending_interrupts(
        thread_state,
        outgoing,
        &event_turn_id,
        queue_pause_error,
    )
    .await;
    handle_turn_interrupted(
        conversation_id,
        event_turn_id,
        turn_aborted_event,
        outgoing,
        thread_state,
    )
    .await;
    // Preserve the same terminal-receipt barrier as normal completion.
    if is_current {
        thread_watch_manager
            .note_turn_aborted(&conversation_id.to_string(), &reason)
            .await;
    }
}
