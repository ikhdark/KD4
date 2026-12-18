use codex_app_server_protocol_types::AccountRateLimitsUpdatedNotification;
use codex_app_server_protocol_types::CodexErrorInfo as V2CodexErrorInfo;
use codex_app_server_protocol_types::ErrorNotification;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RawResponseItemCompletedNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadRollbackResponse;
use codex_app_server_protocol_types::ThreadStatus;
use codex_app_server_protocol_types::ThreadTokenUsage;
use codex_app_server_protocol_types::ThreadTokenUsageUpdatedNotification;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnCompletedNotification;
use codex_app_server_protocol_types::TurnDiffUpdatedNotification;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnInterruptResponse;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnPlanStep;
use codex_app_server_protocol_types::TurnPlanUpdatedNotification;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::TurnTiming;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnDiffEvent;
use codex_utils_absolute_path::AbsolutePathBuf;
use crate::error_code::invalid_request;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::request_processors::normalize_thread_turns_status;
use crate::request_processors::populate_thread_turns_from_history;
use crate::request_processors::thread_from_stored_thread;
use crate::thread_state::ThreadState;
use crate::thread_state::TurnSummary;
use crate::thread_status::ThreadWatchManager;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(super) async fn handle_turn_diff(
    conversation_id: ThreadId,
    event_turn_id: &str,
    turn_diff_event: TurnDiffEvent,
    thread_state: &Mutex<ThreadState>,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = TurnDiffUpdatedNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id.to_string(),
        diff: turn_diff_event.unified_diff,
    };
    let notification = ServerNotification::TurnDiffUpdated(notification);
    thread_state.lock().await.note_turn_snapshot(&notification);
    outgoing.send_server_notification(notification).await;
}

pub(super) async fn handle_turn_plan_update(
    conversation_id: ThreadId,
    event_turn_id: &str,
    plan_update_event: UpdatePlanArgs,
    thread_state: &Mutex<ThreadState>,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = TurnPlanUpdatedNotification {
        thread_id: conversation_id.to_string(),
        turn_id: event_turn_id.to_string(),
        explanation: plan_update_event.explanation,
        plan: plan_update_event
            .plan
            .into_iter()
            .map(TurnPlanStep::from)
            .collect(),
    };
    let notification = ServerNotification::TurnPlanUpdated(notification);
    thread_state.lock().await.note_turn_snapshot(&notification);
    outgoing.send_server_notification(notification).await;
}

struct TurnCompletionMetadata {
    status: TurnStatus,
    error: Option<TurnError>,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    timing: Option<TurnTiming>,
    surfaced_result: Option<codex_protocol::protocol::SurfacedToolResult>,
    origin_connection_id: Option<crate::outgoing_message::ConnectionId>,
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
        )
        .await;
}

pub(super) async fn apply_canonical_item_completed_side_effects(
    thread_manager: &Arc<ThreadManager>,
    thread_watch_manager: &ThreadWatchManager,
    item: &CoreTurnItem,
) {
    match item {
        CoreTurnItem::SubAgentActivity(activity)
            if activity.kind == SubAgentActivityKind::Interrupted =>
        {
            remove_missing_thread_watch(
                thread_manager,
                thread_watch_manager,
                activity.agent_thread_id,
            )
            .await;
        }
        CoreTurnItem::CollabAgentToolCall(item) if item.tool == CoreCollabAgentTool::CloseAgent => {
            for thread_id in &item.receiver_thread_ids {
                remove_missing_thread_watch(thread_manager, thread_watch_manager, *thread_id).await;
            }
        }
        _ => {}
    }
}

async fn remove_missing_thread_watch(
    thread_manager: &Arc<ThreadManager>,
    thread_watch_manager: &ThreadWatchManager,
    thread_id: ThreadId,
) {
    if thread_manager.get_thread(thread_id).await.is_err() {
        thread_watch_manager
            .remove_thread(&thread_id.to_string())
            .await;
    }
}

pub(super) async fn maybe_emit_raw_response_item_completed(
    conversation_id: ThreadId,
    turn_id: &str,
    item: codex_protocol::models::ResponseItem,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = RawResponseItemCompletedNotification {
        thread_id: conversation_id.to_string(),
        turn_id: turn_id.to_string(),
        item,
    };
    outgoing
        .send_server_notification(ServerNotification::RawResponseItemCompleted(notification))
        .await;
}

async fn find_and_remove_turn_summary(
    turn_id: &str,
    thread_state: &Arc<Mutex<ThreadState>>,
) -> TurnSummary {
    let mut state = thread_state.lock().await;
    state.take_turn_summary(turn_id)
}

pub(super) async fn handle_turn_complete(
    conversation_id: ThreadId,
    event_turn_id: String,
    turn_complete_event: TurnCompleteEvent,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: &Arc<Mutex<ThreadState>>,
) {
    let turn_summary = find_and_remove_turn_summary(&event_turn_id, thread_state).await;

    let embedded_error = turn_complete_event.error.as_ref().map(|error| TurnError {
        message: error.message.clone(),
        codex_error_info: error.codex_error_info.clone().map(V2CodexErrorInfo::from),
        additional_details: None,
    });

    let (status, error) = match embedded_error.or(turn_summary.last_error) {
        Some(error) => (TurnStatus::Failed, Some(error)),
        None => (TurnStatus::Completed, None),
    };

    emit_turn_completed_with_status(
        conversation_id,
        event_turn_id,
        TurnCompletionMetadata {
            status,
            error,
            started_at: turn_summary.started_at,
            completed_at: turn_complete_event.completed_at,
            duration_ms: turn_complete_event.duration_ms,
            timing: turn_complete_event.timing.map(|timing| *timing),
            surfaced_result: turn_complete_event.surfaced_result,
            origin_connection_id: turn_summary.origin_connection_id,
        },
        outgoing,
    )
    .await
}

pub(super) async fn handle_turn_interrupted(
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
            timing: turn_aborted_event.timing.map(|timing| *timing),
            surfaced_result: None,
            origin_connection_id: turn_summary.origin_connection_id,
        },
        outgoing,
    )
    .await
}

pub(super) async fn handle_thread_rollback_failed(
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

pub(super) fn thread_rollback_response_from_stored_thread(
    stored_thread: codex_thread_store::StoredThread,
    session_id: String,
    fallback_cwd: &AbsolutePathBuf,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
) -> std::result::Result<ThreadRollbackResponse, String> {
    let thread_id = stored_thread.thread_id;
    let (mut thread, history) =
        thread_from_stored_thread(stored_thread, fallback_cwd);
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

pub(super) async fn respond_to_pending_interrupts(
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

pub(super) async fn handle_token_count_event(
    conversation_id: ThreadId,
    turn_id: String,
    token_count_event: TokenCountEvent,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let TokenCountEvent { info, rate_limits, .. } = token_count_event;
    if let Some(token_usage) = info.map(ThreadTokenUsage::from) {
        let notification = ThreadTokenUsageUpdatedNotification {
            thread_id: conversation_id.to_string(),
            turn_id,
            token_usage,
        };
        outgoing
            .send_component_notification_if_changed(ServerNotification::ThreadTokenUsageUpdated(
                notification,
            ))
            .await;
    }
    if let Some(rate_limits) = rate_limits {
        outgoing
            .send_component_notification_if_changed(ServerNotification::AccountRateLimitsUpdated(
                AccountRateLimitsUpdatedNotification {
                    rate_limits: rate_limits.into(),
                },
            ))
            .await;
    }
}

async fn handle_error(turn_id: &str, error: TurnError, thread_state: &Arc<Mutex<ThreadState>>) {
    let mut state = thread_state.lock().await;
    if let Some(summary) = state.turn_summary_for_mut(turn_id) {
        summary.last_error = Some(error);
    }
}

pub(super) async fn handle_error_notification(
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
