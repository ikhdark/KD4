//! Owns the short status lines that clients see and the model never does.

use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use uuid::Uuid;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::now_unix_timestamp_ms;

/// Names these items in recorded sessions.
const CLIENT_NOTICE_PREFIX: &str = "client_notice_";

/// Shows one line of progress, live and when the thread is reopened. It is never
/// recorded as a response, so no model request contains it. It does not use the
/// turn's own event path either, which would time it as the model's first words.
pub(super) async fn show(sess: &Session, turn_context: &TurnContext, text: String) {
    let id = format!("{CLIENT_NOTICE_PREFIX}{}", Uuid::new_v4());
    let item = |content| {
        TurnItem::AgentMessage(AgentMessageItem {
            id: id.clone(),
            content,
            phase: Some(MessagePhase::Commentary),
            interruption: None,
        })
    };
    let turn_id = turn_context.sub_id.clone();
    // Clients append the delta to the start, so the start has no text.
    let events = [
        EventMsg::ItemStarted(ItemStartedEvent {
            thread_id: sess.thread_id,
            turn_id: turn_id.clone(),
            item: item(Vec::new()),
            started_at_ms: now_unix_timestamp_ms(),
        }),
        EventMsg::AgentMessageContentDelta(AgentMessageContentDeltaEvent {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_id.clone(),
            item_id: id.clone(),
            delta: text.clone(),
        }),
        EventMsg::ItemCompleted(ItemCompletedEvent {
            thread_id: sess.thread_id,
            turn_id: turn_id.clone(),
            item: item(vec![AgentMessageContent::Text { text }]),
            completed_at_ms: now_unix_timestamp_ms(),
        }),
    ];
    for msg in events {
        sess.send_event_raw(Event { id: turn_id.clone(), msg }).await;
    }
}
