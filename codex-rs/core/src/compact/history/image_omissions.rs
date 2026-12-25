//! Owns the marker that counts images left out of a checkpoint.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::stable_context::is_trusted_stable_context_item;

const COMPACT_IMAGE_OMISSION_MARKER: &str =
    "[codex-local-compaction omitted user images: limits exceeded]";

pub(in crate::compact) fn compaction_image_omission_marker(count: usize) -> String {
    format!("{COMPACT_IMAGE_OMISSION_MARKER} Omitted image count: {count}.")
}

pub(super) fn image_omission_count(item: &ResponseItem) -> Option<usize> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "user" || !is_trusted_stable_context_item(item) {
        return None;
    }
    let [ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    parse_image_omission_count(text)
}

pub(in crate::compact) fn parse_image_omission_count(text: &str) -> Option<usize> {
    text.strip_prefix(COMPACT_IMAGE_OMISSION_MARKER)?
        .strip_prefix(" Omitted image count: ")?
        .strip_suffix('.')?
        .parse()
        .ok()
}

pub(in crate::compact) fn inherited_image_omission_count(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .filter_map(image_omission_count)
        .fold(0, usize::saturating_add)
}
