//! Owns when an unstreamed item becomes visible to clients.

use std::sync::Arc;

use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::ImageGenerationItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use tokio::sync::Mutex;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::turn_items::assistant_message_text;

/// Turn-local client publication only. Authored history and finalized facts
/// retain their existing owner; rejected candidates never become completed UI items.
#[derive(Default)]
pub(crate) struct DeferredFinalOutput {
    pub(super) items: Mutex<Vec<TurnItem>>,
}

pub(crate) fn deferred_final_output(
    turn: &TurnContext,
    item: &TurnItem,
) -> Option<Arc<DeferredFinalOutput>> {
    match item {
        TurnItem::AgentMessage(message)
            if !matches!(message.phase, Some(MessagePhase::Commentary | MessagePhase::PartialAnswer)) =>
        {
            turn.extension_data.get::<DeferredFinalOutput>()
        }
        _ => None,
    }
}

pub(crate) async fn publish_deferred_final_output(
    sess: &Session,
    turn: &TurnContext,
    accepted: &codex_protocol::protocol::AcceptedFinalMessage,
) {
    let Some(buffer) = turn.extension_data.remove::<DeferredFinalOutput>() else {
        return;
    };
    // Never hold the buffer lock while acquiring session/event locks.
    let items = std::mem::take(&mut *buffer.items.lock().await);
    // A repair may reuse the rejected candidate's provider ID. Only the
    // accepted text and phase may reach the UI, and only once.
    if let Some(item) = items.into_iter().rev().find(|item| {
        let TurnItem::AgentMessage(message) = item else { return false };
        message.id == accepted.item_id
            && (message.phase == Some(MessagePhase::FinalAnswer))
                == (accepted.origin == codex_protocol::protocol::AcceptedFinalMessageOrigin::AssistantFinal)
            && assistant_message_text(message) == accepted.text
    }) {
        emit_synthetic_item_start(sess, turn, &item).await;
        sess.emit_turn_item_completed(turn, item).await;
    }
}

/// An item that never streamed (including contributor rewrites) needs a
/// synthetic start. Clients append the finalized delta to the start, so
/// never include that same text in both notifications.
pub(crate) async fn emit_synthetic_item_start(
    sess: &Session,
    turn_context: &TurnContext,
    turn_item: &TurnItem,
) {
    let synthetic_start;
    let started_item = match turn_item {
        TurnItem::AgentMessage(message) => {
            synthetic_start = TurnItem::AgentMessage(AgentMessageItem {
                id: message.id.clone(),
                phase: message.phase.clone(),
                interruption: message.interruption.clone(),
                content: Vec::new(),
            });
            &synthetic_start
        }
        // Terminal image state belongs only to completion.
        TurnItem::ImageGeneration(image) => {
            synthetic_start = TurnItem::ImageGeneration(ImageGenerationItem {
                id: image.id.clone(),
                status: codex_protocol::items::ImageGenerationStatus::InProgress.as_str().to_owned(),
                revised_prompt: None,
                result: None,
                error: None,
                saved_path: None,
                provider_usage: None,
            });
            &synthetic_start
        }
        item => item,
    };
    sess.emit_turn_item_started(turn_context, started_item).await;
    let TurnItem::AgentMessage(agent_message) = turn_item else {
        return;
    };
    let text = assistant_message_text(agent_message);
    if text.is_empty() {
        return;
    }
    sess.send_event(
        turn_context,
        codex_protocol::protocol::EventMsg::AgentMessageContentDelta(
            codex_protocol::protocol::AgentMessageContentDeltaEvent {
                thread_id: sess.thread_id.to_string(),
                turn_id: turn_context.sub_id.clone(),
                item_id: turn_item.id(),
                delta: text,
            },
        ),
    )
    .await;
}
