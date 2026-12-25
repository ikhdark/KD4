//! Owns how one history item divides into classified stable sections.

use std::collections::HashSet;

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::stable_context::StableContextKind;
use crate::stable_context::StableContextSlot;
use crate::stable_context::classification::StablePayload;
use crate::stable_context::classification::classify_stable_text;
use crate::stable_context::classification::is_legacy_repository_observation;
use crate::stable_context::classification::known_open_marker_kind;
use crate::stable_context::is_trusted_stable_context_item;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StableItemSignatureEntry<'a> {
    pub(super) slot: StableContextSlot,
    pub(super) role: &'a str,
    pub(super) payload: &'a str,
    pub(super) payload_state: StablePayload,
}

/// One classified section and the content items it occupies. A presence
/// marker and its following payload form a single section.
pub(super) struct StableItemSection<'a> {
    pub(super) entry: StableItemSignatureEntry<'a>,
    pub(super) content: std::ops::Range<usize>,
}

pub(crate) fn stable_content_sections(
    item: &ResponseItem,
) -> Vec<(std::ops::Range<usize>, StableContextKind, &str)> {
    stable_item_signature(item)
        .unwrap_or_default()
        .into_iter()
        .map(|section| {
            (
                section.content,
                section.entry.slot.kind(),
                section.entry.payload,
            )
        })
        .collect()
}

pub(super) fn stable_item_signature(item: &ResponseItem) -> Option<Vec<StableItemSection<'_>>> {
    match classify_stable_item(item) {
        StableItemState::Parsed(signature) if !signature.is_empty() => Some(signature),
        _ => None,
    }
}

pub(super) enum StableItemState<'a> {
    Parsed(Vec<StableItemSection<'a>>),
    /// A mixed or ambiguous message stays whole. Fail open for its kinds, not
    /// for independent, well-formed instruction sources. The sections found
    /// beside the ambiguity remain available for measurement.
    Ambiguous(HashSet<StableContextKind>, Vec<StableItemSection<'a>>),
}

pub(super) fn classify_stable_item(item: &ResponseItem) -> StableItemState<'_> {
    let ResponseItem::Message { role, content, .. } = item else {
        return StableItemState::Parsed(Vec::new());
    };
    if !is_trusted_stable_context_item(item) {
        return StableItemState::Parsed(Vec::new());
    }
    let mut kinds = HashSet::new();
    let mut ambiguous = false;
    let mut signature = Vec::new();
    let mut content_index = 0;
    while let Some(content_item) = content.get(content_index) {
        let ContentItem::InputText { text } = content_item else {
            ambiguous = true;
            content_index += 1;
            continue;
        };
        let Some(classification) = classify_stable_text(role, text) else {
            if let Some(kind) = known_open_marker_kind(text)
                && !is_legacy_repository_observation(role, text)
            {
                kinds.insert(kind);
                ambiguous = true;
            }
            content_index += 1;
            continue;
        };
        kinds.insert(classification.slot.kind());
        let (payload, consumed) = match classification.payload {
            StablePayload::Inline | StablePayload::Removed => (text.as_str(), 1),
            StablePayload::FollowingText => {
                let Some(ContentItem::InputText { text }) = content.get(content_index + 1) else {
                    ambiguous = true;
                    content_index += 1;
                    continue;
                };
                (text.as_str(), 2)
            }
        };
        signature.push(StableItemSection {
            entry: StableItemSignatureEntry {
                slot: classification.slot,
                role,
                payload,
                payload_state: classification.payload,
            },
            content: content_index..content_index + consumed,
        });
        content_index += consumed;
    }
    // Splitting a registered fragment away from images or output text would
    // alter its model-visible structure. Ordinary assistant/image history
    // names no kind and remains eligible for projection.
    if ambiguous && !kinds.is_empty() {
        StableItemState::Ambiguous(kinds, signature)
    } else {
        StableItemState::Parsed(signature)
    }
}
