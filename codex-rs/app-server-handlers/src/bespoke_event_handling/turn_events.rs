//! In-progress turn notices: diff, plan, raw item, token count, error.

use codex_app_server_protocol_types::AccountRateLimitsUpdatedNotification;
use codex_app_server_protocol_types::ErrorNotification;
use codex_app_server_protocol_types::RawResponseItemCompletedNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadTokenUsage;
use codex_app_server_protocol_types::ThreadTokenUsageUpdatedNotification;
use codex_app_server_protocol_types::TurnDiffUpdatedNotification;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnPlanStep;
use codex_app_server_protocol_types::TurnPlanUpdatedNotification;
use codex_protocol::ThreadId;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TurnDiffEvent;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::ThreadState;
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
