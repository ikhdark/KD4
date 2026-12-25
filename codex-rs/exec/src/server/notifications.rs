//! Owns which server notifications belong to the running turn.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem as AppServerThreadItem;
use codex_app_server_protocol_types::TurnCompletedNotification;
use tracing::warn;

use crate::event_processor;
use crate::recovery::should_backfill_turn_completed_items;

pub(crate) fn lagged_event_warning_message(skipped: usize) -> String {
    format!("in-process app-server event stream lagged; dropped {skipped} events")
}

pub(crate) fn should_process_notification(
    notification: &ServerNotification,
    thread_id: &str,
    turn_id: &str,
) -> bool {
    match notification {
        ServerNotification::ConfigWarning(_) | ServerNotification::DeprecationNotice(_) => true,
        // TODO(anp) resolve duplicate startup warnings
        ServerNotification::Warning(notification) => notification
            .thread_id
            .as_deref()
            .is_none_or(|candidate| candidate == thread_id),
        ServerNotification::Error(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::HookCompleted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::HookStarted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::ItemCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ItemStarted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::AgentMessageDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::CommandExecutionOutputDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::McpToolCallProgress(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelRerouted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelVerification(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ThreadTokenUsageUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        ServerNotification::TurnDiffUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnPlanUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnStarted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        _ => false,
    }
}

pub(crate) async fn prepare_server_notification(
    thread_id: &str,
    turn_id: &str,
    streamed_final_message_seen: bool,
    notification: &mut ServerNotification,
    recover_items: impl AsyncFnOnce(&TurnCompletedNotification)
        -> Result<Vec<AppServerThreadItem>, String>,
) -> Result<bool, String> {
    // Filter before opening history: attached agents' completions are not ours to recover.
    if !should_process_notification(notification, thread_id, turn_id) {
        return Ok(false);
    }
    if !should_backfill_turn_completed_items(notification) {
        return Ok(true);
    }
    let ServerNotification::TurnCompleted(payload) = notification else {
        return Ok(true);
    };
    // Terminal notifications can survive queue pressure that drops item completions.
    match recover_items(payload).await {
        Ok(items) => payload.turn.items = items,
        Err(error) => {
            let message = format!("failed to recover completed turn output: {error}");
            if payload.turn.status == codex_app_server_protocol_types::TurnStatus::Completed
                && event_processor::authoritative_final_message(payload).is_none()
                && !streamed_final_message_seen
            {
                return Err(message);
            }
            // Missing tool reconciliation must not invalidate an authoritative final result.
            warn!(target: crate::EXEC_LOG_TARGET, "{message}");
        }
    }
    Ok(true)
}
