//! Owns publishing a turn item's progress from start to completion.

use std::sync::Arc;

use codex_app_server_protocol_projection::item_event_to_server_notification;
use codex_app_server_protocol_projection::stream_item_event_to_server_notification;
use codex_app_server_protocol_types::ServerNotification;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;

use crate::bespoke_event_handling::closed_agent_watch::apply_canonical_item_completed_side_effects;
use crate::bespoke_event_handling::command_output::CommandOutputDecoder;
use crate::dynamic_tools::dynamic_tool_call_params;
use crate::dynamic_tools::request_dynamic_tool_call;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_status::ThreadWatchManager;

pub(super) async fn publish_item_started(
    event: ItemStartedEvent,
    event_turn_id: &str,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let dynamic_tool_call_params = dynamic_tool_call_params(&event, conversation_id);
    let notification = item_event_to_server_notification(
        EventMsg::ItemStarted(event),
        &conversation_id.to_string(),
        event_turn_id,
    );
    outgoing.send_server_notification(notification).await;
    if let Some(params) = dynamic_tool_call_params {
        request_dynamic_tool_call(params, conversation, outgoing).await;
    }
}

pub(super) async fn publish_item_delta(
    msg: EventMsg,
    event_turn_id: &str,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let Some(mut notification) = stream_item_event_to_server_notification(
        msg,
        &conversation_id.to_string(),
        event_turn_id,
    ) else {
        return;
    };
    if let ServerNotification::AgentMessageDelta(delta) = &mut notification
        && codex_protocol::timing::observations::enabled()
    {
        delta.source_occurrence = codex_protocol::timing::observations::record(
            "output_emitted", &delta.thread_id, &delta.turn_id, &delta.item_id,
            serde_json::json!({"method":"item/agentMessage/delta",
                "utf16_units":delta.delta.encode_utf16().count()}),
        ).map(|receipt| receipt.id);
    }
    outgoing.send_server_notification(notification).await;
}

pub(super) async fn publish_item_update(
    msg: EventMsg,
    event_turn_id: &str,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let notification = item_event_to_server_notification(
        msg,
        &conversation_id.to_string(),
        event_turn_id,
    );
    outgoing.send_server_notification(notification).await;
}

pub(super) async fn publish_item_completed(
    event: ItemCompletedEvent,
    event_turn_id: &str,
    conversation_id: ThreadId,
    outgoing: &ThreadScopedOutgoingMessageSender,
    command_output: &mut CommandOutputDecoder,
    thread_manager: &Arc<ThreadManager>,
    thread_watch_manager: &ThreadWatchManager,
) {
    if let CoreTurnItem::CommandExecution(item) = &event.item {
        command_output.finish(conversation_id, &event.turn_id, &item.id, outgoing).await;
    }
    apply_canonical_item_completed_side_effects(
        thread_manager,
        thread_watch_manager,
        &event.item,
    )
    .await;
    let notification = item_event_to_server_notification(
        EventMsg::ItemCompleted(event),
        &conversation_id.to_string(),
        event_turn_id,
    );
    outgoing.send_server_notification(notification).await;
}
