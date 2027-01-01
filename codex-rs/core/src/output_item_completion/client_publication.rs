//! Owns when an unstreamed item becomes visible to clients.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;

use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::ImageGenerationItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::AcceptedFinalMessage;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::turn_items::assistant_message_text;

const STOPPED_WHILE_CHECKED: &str =
    "_This turn was stopped before KD4 finished checking this answer._";
const SENT_BACK: &str =
    "_KD4 sent this answer back for more work, and the turn ended before there was another one. It may be incomplete._";

/// Turn-local client publication only. Authored history and finalized facts
/// retain their existing owner; rejected candidates never become completed UI items.
#[derive(Default)]
pub(crate) struct DeferredFinalOutput {
    pub(super) items: Mutex<Vec<TurnItem>>,
    /// The finished answer of the newest request, while its checks decide about it.
    held: StdMutex<Option<AcceptedFinalMessage>>,
}

impl DeferredFinalOutput {
    pub(crate) fn hold(&self, answer: Option<AcceptedFinalMessage>) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = answer;
    }

    pub(crate) fn is_held(&self) -> bool {
        self.held.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// A repair may reuse the rejected candidate's provider ID. Only the
    /// accepted text and phase may reach the UI, and only once.
    async fn take(&self, accepted: &AcceptedFinalMessage) -> Option<AgentMessageItem> {
        find_answer(std::mem::take(&mut *self.items.lock().await), accepted)
    }
}

fn find_answer(items: Vec<TurnItem>, answer: &AcceptedFinalMessage) -> Option<AgentMessageItem> {
    items.into_iter().rev().find_map(|item| match item {
        TurnItem::AgentMessage(message)
            if message.id == answer.item_id
                && (message.phase == Some(MessagePhase::FinalAnswer))
                    == (answer.origin == codex_protocol::protocol::AcceptedFinalMessageOrigin::AssistantFinal)
                && assistant_message_text(&message) == answer.text => Some(message),
        _ => None,
    })
}

/// The newest answer that went back to the model instead of to the client.
struct SentBackAnswer(AgentMessageItem);

/// Withdraws the held answer, because the model is asked for another one.
pub(crate) fn send_back_held_answer(turn: &TurnContext) {
    let Some(buffer) = turn.extension_data.remove::<DeferredFinalOutput>() else {
        return;
    };
    let held = buffer.held.lock().unwrap_or_else(PoisonError::into_inner).take();
    // The request that filled the buffer has ended, so nobody else holds it.
    if let Some(answer) = held
        && let Ok(mut items) = buffer.items.try_lock()
        && let Some(message) = find_answer(std::mem::take(&mut *items), &answer)
    {
        turn.extension_data.insert(SentBackAnswer(message));
    }
}

/// When the user last got new text in this turn, or when the turn began.
struct LastVisibleText(StdMutex<Instant>);

fn last_visible(turn: &TurnContext) -> Arc<LastVisibleText> {
    turn.extension_data.get_or_init(|| LastVisibleText(StdMutex::new(Instant::now())))
}

pub(crate) fn note_visible_text(turn: &TurnContext) {
    *last_visible(turn).0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
}

pub(crate) fn last_visible_text(turn: &TurnContext) -> Instant {
    *last_visible(turn).0.lock().unwrap_or_else(PoisonError::into_inner)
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
    accepted: &AcceptedFinalMessage,
) {
    turn.extension_data.remove::<SentBackAnswer>();
    let Some(buffer) = turn.extension_data.remove::<DeferredFinalOutput>() else {
        return;
    };
    // Never hold the buffer lock while acquiring session/event locks.
    if let Some(message) = buffer.take(accepted).await {
        let item = TurnItem::AgentMessage(message);
        emit_synthetic_item_start(sess, turn, &item).await;
        sess.emit_turn_item_completed(turn, item).await;
    }
}

/// An answer that was finished when the user stopped the turn is still worth reading,
/// so it is shown and says that it was not checked. The worker may still be running:
/// whoever takes the buffer publishes, so the answer appears once. History keeps it as
/// the model wrote it.
pub(crate) async fn publish_interrupted_final_output(sess: &Session, turn: &TurnContext) {
    if let Some(buffer) = turn.extension_data.remove::<DeferredFinalOutput>() {
        let held = buffer.held.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(answer) = held
            && let Some(message) = buffer.take(&answer).await
        {
            publish_with_remark(sess, turn, message, STOPPED_WHILE_CHECKED).await;
            return;
        }
    }
    publish_sent_back_answer(sess, turn).await;
}

/// The turn ends without the answer that it asked for, so the one before it is what there is.
pub(crate) async fn publish_sent_back_answer(sess: &Session, turn: &TurnContext) {
    if let Some(answer) = turn.extension_data.remove::<SentBackAnswer>() {
        publish_with_remark(sess, turn, answer.0.clone(), SENT_BACK).await;
    }
}

async fn publish_with_remark(sess: &Session, turn: &TurnContext, mut message: AgentMessageItem, remark: &str) {
    // A caller that asked for a schema cannot read an answer with a remark.
    if turn.final_output_json_schema.is_some() {
        return;
    }
    let text = assistant_message_text(&message);
    message.content = vec![AgentMessageContent::Text { text: format!("{}\n\n{remark}", text.trim_end()) }];
    let item = TurnItem::AgentMessage(message);
    emit_synthetic_item_start(sess, turn, &item).await;
    sess.emit_turn_item_completed(turn, item).await;
}

/// An item that never streamed needs a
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
    note_visible_text(turn_context);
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
