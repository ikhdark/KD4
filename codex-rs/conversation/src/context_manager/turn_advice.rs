//! Turn advice lifetime, replay notices and retirement at history boundaries.

use super::history::completed_turn_boundary;
use super::history::is_user_turn_boundary;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashSet;

pub const TURN_ADVICE_ITEM_ID_BASE: &str = "msg_turn_advice";
pub(crate) const TURN_ADVICE_ITEM_ID_PREFIX: &str = "msg_turn_advice_";
const EARLIER_ADVICE_EXPIRED: &str = concat!(
    "Turn-scoped advice from earlier turns has expired. ",
    "Do not follow it in any later turn.",
);
const ADVICE_FROM_OTHER_TURN: &str = concat!(
    "The immediately preceding turn-scoped advice is from a different turn. ",
    "It is historical only; do not follow it.",
);
const PERSISTENT_CONTEXT_UNCHANGED: &str =
    "Persistent developer instructions and tool availability are unchanged.";

pub(crate) fn is_turn_local_advice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().starts_with(TURN_ADVICE_ITEM_ID_PREFIX))
}

fn turn_advice_expired(
    index: usize,
    item: &ResponseItem,
    current_turn: Option<&str>,
    completed: Option<usize>,
) -> bool {
    is_turn_local_advice(item)
        && (completed.is_some_and(|boundary| index < boundary)
            || current_turn.is_some_and(|turn| item.turn_id().is_some_and(|owner| owner != turn)))
}

pub fn current_turn_advice_items(
    items: &[ResponseItem],
) -> impl Iterator<Item = (usize, &ResponseItem)> {
    let current_turn = items.iter().rev().find(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id);
    let completed = completed_turn_boundary(items);
    items.iter().enumerate().filter(move |(index, item)| {
        !turn_advice_expired(*index, item, current_turn, completed)
    })
}

/// Preserve already sent advice bytes in sampling history and end their
/// authority at the same marked turn boundary on every replay.
pub(super) fn append_turn_advice_expiry_notices(items: &mut Vec<ResponseItem>) {
    let Some(first_scoped_advice) = items
        .iter()
        .position(|item| is_turn_local_advice(item) && item.turn_id().is_some())
    else {
        return;
    };
    let mut current_turn = items[..first_scoped_advice]
        .iter()
        .rfind(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id);
    let mut advice_owners = HashSet::new();
    let mut notices = Vec::new();
    for (index, item) in items.iter().enumerate().skip(first_scoped_advice) {
        if is_user_turn_boundary(item) {
            current_turn = item.turn_id();
            if let Some(turn) = current_turn {
                let previous_count = advice_owners.len();
                advice_owners.retain(|owner| *owner == turn);
                if advice_owners.len() != previous_count {
                    notices.push((index, EARLIER_ADVICE_EXPIRED));
                }
            }
        } else if is_turn_local_advice(item)
            && let Some(owner) = item.turn_id()
        {
            if current_turn.is_some_and(|turn| owner != turn) {
                notices.push((index + 1, ADVICE_FROM_OTHER_TURN));
            } else {
                advice_owners.insert(owner);
            }
        }
    }
    if notices.is_empty() {
        return;
    }
    let mut projected = Vec::with_capacity(items.len() + notices.len());
    let mut source = std::mem::take(items).into_iter();
    let mut copied = 0;
    for (index, text) in notices {
        projected.extend(source.by_ref().take(index - copied));
        projected.push(ResponseItem::Message {
            id: None,
            role: "developer".into(),
            content: vec![ContentItem::InputText {
                text: format!("{text} {PERSISTENT_CONTEXT_UNCHANGED}"),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        });
        copied = index;
    }
    projected.extend(source);
    *items = projected;
}

pub(crate) fn retire_expired_turn_advice(items: &mut Vec<ResponseItem>) {
    let current_turn = items
        .iter()
        .rev()
        .find(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id)
        .map(str::to_string);
    let completed = completed_turn_boundary(items);
    let mut index = 0;
    items.retain(|item| {
        let expired = turn_advice_expired(index, item, current_turn.as_deref(), completed);
        index += 1;
        !expired
    });
}
