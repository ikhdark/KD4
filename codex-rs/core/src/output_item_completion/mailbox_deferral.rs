//! Owns whether a completed message closes mailbox delivery for the turn.

use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;

use super::turn_items::last_assistant_message_from_item;

pub(super) fn defers_mailbox_delivery(phase: Option<&MessagePhase>, has_text: impl FnOnce() -> bool) -> bool {
    match phase {
        Some(MessagePhase::FinalAnswer) => true,
        Some(MessagePhase::Commentary | MessagePhase::PartialAnswer) => false,
        // Providers without explicit phases close delivery only for nonblank text.
        None => has_text(),
    }
}

pub(super) fn completed_item_defers_mailbox_delivery_to_next_turn(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, phase, .. } => {
            if role != "assistant" {
                return false;
            }
            defers_mailbox_delivery(phase.as_ref(), || last_assistant_message_from_item(item).is_some())
        }
        _ => false,
    }
}
