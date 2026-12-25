//! Owns which leading history items a request builder may send with its envelope.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use super::MULTI_AGENT_USAGE_HINT_PRESENT_MARKER;
use super::classification::classify_stable_text;
use super::item_identity::is_trusted_stable_context_item;
use super::slots::StableContextSlot;

/// Indices of the leading history items that a request builder may send
/// with its envelope: trusted developer items that carry only the present
/// multi-agent usage hint or only the multi-agent mode block. Their text does
/// not depend on the workspace, unlike permissions, environment or repository
/// context. Only the leading developer run is searched, so no user or later
/// item changes relative order.
pub fn envelope_shared_context_indices<'a>(
    history: impl IntoIterator<Item = &'a ResponseItem>,
) -> Vec<usize> {
    history
        .into_iter()
        .take_while(|item| matches!(item, ResponseItem::Message { role, .. } if role == "developer"))
        .enumerate()
        .filter(|(_, item)| is_envelope_shared_context_item(item))
        .map(|(index, _)| index)
        .collect()
}

fn is_envelope_shared_context_item(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    role == "developer"
        && is_trusted_stable_context_item(item)
        && match content.as_slice() {
            [ContentItem::InputText { text: marker }, ContentItem::InputText { .. }] => {
                marker.trim() == MULTI_AGENT_USAGE_HINT_PRESENT_MARKER
            }
            [ContentItem::InputText { text }] => classify_stable_text(role, text)
                .is_some_and(|classification| classification.slot == StableContextSlot::MultiAgent),
            _ => false,
        }
}
