//! Removal of sections whose value is unchanged since an earlier delivery.

use super::is_trusted_stable_context_item;
use super::StableContextSlot;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use crate::context::world_state::AgentsMdState;
use std::collections::HashMap;
use std::collections::HashSet;
use crate::stable_context::item_sections::StableItemSignatureEntry;
use crate::stable_context::item_sections::StableItemState;
use crate::stable_context::item_sections::classify_stable_item;

/// Removes unchanged non-volatile stable sections that are already the latest
/// value of their slot in history. A full startup reinjection caused by one
/// changed fragment therefore appends only its changed and volatile sections;
/// an item with nothing left is removed. Unclassified content is retained;
/// untrusted or ambiguous items remain whole. Volatile sections stay turn-scoped.
pub fn filter_unchanged_stable_context_items(
    history: &[ResponseItem],
    candidates: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    filter_unchanged_sections(history, candidates, |slot| !slot.is_volatile())
}

/// Removes identical repeats from a whole sampling history before latest-wins
/// retirement. History keeps a repeated volatile section with its turn, but in
/// the request retirement would delete the original occurrence in favor of the
/// repeat and rewrite the cached prefix. Slots that keep only their latest
/// value therefore retain the original; turn-gated, order-gated and snapshot
/// slots keep their repeats.
pub(crate) fn filter_unchanged_sampling_context_items(
    items: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    filter_unchanged_sections(&[], items, |slot| {
        !slot.is_volatile() || slot.keeps_only_latest_value()
    })
}

pub(crate) fn has_trusted_repository_diff(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "user" && is_trusted_stable_context_item(item)
            && content.iter().any(|part| matches!(part, ContentItem::InputText { text }
                if AgentsMdState::is_update_text(text))))
}

fn filter_unchanged_sections(
    history: &[ResponseItem],
    candidates: Vec<ResponseItem>,
    filterable: impl Fn(StableContextSlot) -> bool,
) -> Vec<ResponseItem> {
    let mut pending_slots = HashSet::new();
    for item in &candidates {
        if let StableItemState::Parsed(signature) = classify_stable_item(item) {
            pending_slots.extend(signature.into_iter()
                .map(|section| section.entry.slot)
                .filter(|slot| filterable(*slot)));
        }
    }
    let mut latest = HashMap::<StableContextSlot, StableItemSignatureEntry>::new();
    for item in history.iter().rev() {
        if pending_slots.is_empty() {
            break;
        }
        if has_trusted_repository_diff(item) {
            pending_slots.remove(&StableContextSlot::Repository);
        }
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature.into_iter().rev() {
                    if pending_slots.remove(&section.entry.slot) {
                        latest.insert(section.entry.slot, section.entry);
                    }
                }
            }
            StableItemState::Ambiguous(kinds, _) => {
                pending_slots.retain(|slot| !kinds.contains(&slot.kind()));
            }
        }
    }

    let removed_content = candidates
        .iter()
        .map(|item| {
            let mut removed = Vec::new();
            let has_repository_diff = has_trusted_repository_diff(item);
            match classify_stable_item(item) {
                StableItemState::Parsed(signature) => for section in signature {
                    let slot = section.entry.slot;
                    // Compare against the value at this position, not the value
                    // before the message. A -> [B, A] must keep both updates.
                    if filterable(slot)
                        && !(has_repository_diff && slot == StableContextSlot::Repository)
                        && latest.get(&slot) == Some(&section.entry)
                    {
                        removed.push(section.content);
                    }
                    latest.insert(slot, section.entry);
                },
                StableItemState::Ambiguous(kinds, _) => latest.retain(|slot, _| !kinds.contains(&slot.kind())),
            }
            if has_repository_diff {
                latest.remove(&StableContextSlot::Repository);
            }
            removed
        })
        .collect::<Vec<_>>();
    candidates
        .into_iter()
        .zip(removed_content)
        .filter_map(|(mut item, removed)| {
            if removed.is_empty() {
                return Some(item);
            }
            let ResponseItem::Message { content, .. } = &mut item else {
                return Some(item);
            };
            // Section ranges may arrive out of order or overlap.
            // Mark their union before visiting content in order.
            let mut removed_parts = vec![false; content.len()];
            for range in removed {
                removed_parts[range].fill(true);
            }
            let mut keep = removed_parts.into_iter().map(|removed| !removed);
            content.retain(|_| keep.next().unwrap_or(true));
            (!content.is_empty()).then_some(item)
        })
        .collect()
}
