use super::classification::classify_stable_text;
use super::classification::is_legacy_repository_observation;
use super::classification::known_open_marker_kind;
use super::classification::StablePayload;
use super::DEVELOPER_INSTRUCTIONS_PRESENT_MARKER;
use super::DEVELOPER_INSTRUCTIONS_REMOVED_MARKER;
use super::ENVIRONMENT_REMOVED;
use super::is_trusted_stable_context_item;
use super::mark_trusted_stable_context_item;
use super::MULTI_AGENT_USAGE_HINT_PRESENT_MARKER;
use super::MULTI_AGENT_USAGE_HINT_REMOVED_MARKER;
use super::PERMISSIONS_REMOVED;
use super::SKILL_CATALOG_REMOVED;
use super::SKILL_USAGE_REMOVED;
use super::StableContextKind;
use super::StableContextSlot;
use super::SUBAGENTS_REMOVED;
use super::turn_contribution_removal;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use crate::context::ContextualUserFragment;
use crate::context::MultiAgentModeInstructions;
use crate::context::PersonalitySpecInstructions;
use crate::context::world_state::AgentsMdState;
use crate::context::world_state::EnvironmentTimeState;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StableItemSignatureEntry<'a> {
    slot: StableContextSlot,
    role: &'a str,
    payload: &'a str,
    payload_state: StablePayload,
}

/// One classified section and the content items it occupies. A presence
/// marker and its following payload form a single section.
struct StableItemSection<'a> {
    entry: StableItemSignatureEntry<'a>,
    content: std::ops::Range<usize>,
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

fn stable_item_signature(item: &ResponseItem) -> Option<Vec<StableItemSection<'_>>> {
    match classify_stable_item(item) {
        StableItemState::Parsed(signature) if !signature.is_empty() => Some(signature),
        _ => None,
    }
}

enum StableItemState<'a> {
    Parsed(Vec<StableItemSection<'a>>),
    Ambiguous(HashSet<StableContextKind>),
}

fn classify_stable_item(item: &ResponseItem) -> StableItemState<'_> {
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
    if ambiguous && !kinds.is_empty() {
        StableItemState::Ambiguous(kinds)
    } else {
        StableItemState::Parsed(signature)
    }
}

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

/// A user-role replacement cannot revoke a source's earlier developer policy.
/// Withdraw at the old authority before delivering the lower-authority value.
pub fn turn_contribution_authority_retractions(
    history: &[ResponseItem],
    candidates: &[ResponseItem],
) -> Vec<String> {
    let downgraded = candidates
        .iter()
        .filter_map(stable_item_signature)
        .flatten()
        .filter_map(|section| match section.entry.slot {
            StableContextSlot::TurnContribution(index) if section.entry.role == "user" => Some(index),
            _ => None,
        })
        .collect::<HashSet<_>>();
    if downgraded.is_empty() {
        return Vec::new();
    }
    let mut latest = HashMap::new();
    for section in history.iter().filter_map(stable_item_signature).flatten() {
        if let StableContextSlot::TurnContribution(index) = section.entry.slot
            && downgraded.contains(&index)
        {
            latest.insert(index, section.entry);
        }
    }
    let mut indices = latest.into_iter().filter_map(|(index, entry)| {
        (entry.role == "developer"
            && entry.payload_state != StablePayload::Removed).then_some(index)
    }).collect::<Vec<_>>();
    indices.sort_unstable();
    indices.into_iter().map(turn_contribution_removal).collect()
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
            StableItemState::Ambiguous(kinds) => {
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
                StableItemState::Ambiguous(kinds) => latest.retain(|slot, _| !kinds.contains(&slot.kind())),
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

/// Only the canonical body is valid in the trusted delegation-policy slot.
/// This is a model-input projection, not a rewrite of saved conversation data.
pub(crate) fn retain_current_multi_agent_policy(items: &mut Vec<ResponseItem>) {
    let mut retained_policy = false;
    items.retain_mut(|item| {
        if !is_trusted_stable_context_item(item) {
            return true;
        }
        let ResponseItem::Message { role, content, .. } = item else {
            return true;
        };
        if role != "developer" {
            return true;
        }
        let had_content = !content.is_empty();
        let mut following_payload = false;
        content.retain(|part| {
            if std::mem::take(&mut following_payload) {
                return true;
            }
            let ContentItem::InputText { text } = part else {
                return true;
            };
            following_payload = matches!(
                text.trim(),
                DEVELOPER_INSTRUCTIONS_PRESENT_MARKER | MULTI_AGENT_USAGE_HINT_PRESENT_MARKER
            );
            if !text.trim_start().starts_with(MULTI_AGENT_MODE_OPEN_TAG) {
                return true;
            }
            if retained_policy || !MultiAgentModeInstructions::is_current_text(text) {
                return false;
            }
            retained_policy = true;
            true
        });
        !had_content || !content.is_empty()
    });
}

fn stable_identity_sections(
    text: Option<&str>,
    present_marker: &str,
    removed_marker: &str,
) -> Vec<String> {
    match text.filter(|text| !text.is_empty()) {
        Some(text) => vec![present_marker.to_string(), text.to_string()],
        None => vec![removed_marker.to_string()],
    }
}

/// Removal markers that would retract a slot `history` currently represents as
/// present. Any other lone removal marker retracts nothing and is noise.
pub fn retractable_markers(history: &[ResponseItem]) -> Vec<&'static str> {
    let mut slots = [
        (StableContextSlot::DeveloperInstructions, DEVELOPER_INSTRUCTIONS_REMOVED_MARKER, None),
        (StableContextSlot::MultiAgentUsageHint, MULTI_AGENT_USAGE_HINT_REMOVED_MARKER, None),
        (StableContextSlot::SkillCatalog, SKILL_CATALOG_REMOVED, None),
        (StableContextSlot::SkillUsage, SKILL_USAGE_REMOVED, None),
    ];
    for item in history.iter().rev() {
        if slots.iter().all(|(_, _, present)| present.is_some()) {
            break;
        }
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature.into_iter().rev() {
                    if let Some((_, _, present)) = slots.iter_mut().find(|(slot, _, _)| *slot == section.entry.slot) {
                        present.get_or_insert(section.entry.payload_state != StablePayload::Removed);
                    }
                }
            }
            StableItemState::Ambiguous(kinds) => {
                for (slot, _, present) in &mut slots {
                    if kinds.contains(&slot.kind()) {
                        // Unknown effective value: retain an explicit retraction.
                        present.get_or_insert(true);
                    }
                }
            }
        }
    }
    slots.into_iter().filter_map(|(_, marker, present)| present.unwrap_or(false).then_some(marker)).collect()
}

pub fn disabled_builtin_retractions(
    history: &[ResponseItem],
    permissions: bool,
    environment: bool,
    personality: bool,
) -> Vec<ResponseItem> {
    let mut latest = HashMap::new();
    let mut ambiguous = HashSet::new();
    for item in history {
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature {
                    ambiguous.remove(&section.entry.slot.kind());
                    latest.insert(section.entry.slot, section.entry);
                }
            }
            StableItemState::Ambiguous(kinds) => ambiguous.extend(kinds),
        }
    }
    let personality_reset = PersonalitySpecInstructions::reset().render();
    [
        (
            permissions,
            "developer",
            StableContextSlot::Permissions,
            PERMISSIONS_REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::Environment,
            ENVIRONMENT_REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::EnvironmentTime,
            EnvironmentTimeState::REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::Subagents,
            SUBAGENTS_REMOVED,
        ),
        (
            personality,
            "developer",
            StableContextSlot::Personality,
            personality_reset.as_str(),
        ),
    ]
    .into_iter()
    .filter(|&(enabled, _role, slot, marker)| {
        !enabled && (ambiguous.contains(&slot.kind()) || latest.get(&slot).is_some_and(|entry|
            entry.payload != marker || entry.payload_state == StablePayload::FollowingText))
    })
    .map(|(_enabled, role, _slot, marker)| {
        let mut item = ResponseItem::Message {
            id: None,
            role: role.into(),
            content: vec![ContentItem::InputText {
                text: marker.into(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        mark_trusted_stable_context_item(&mut item);
        item
    })
    .collect()
}

/// True when identity sections are only a removal marker that retracts nothing.
pub fn is_redundant_retraction(sections: &[String], retractable: &[&str]) -> bool {
    matches!(
        sections,
        [marker] if (marker == DEVELOPER_INSTRUCTIONS_REMOVED_MARKER
            || marker == MULTI_AGENT_USAGE_HINT_REMOVED_MARKER)
            && !retractable.contains(&marker.as_str())
    )
}

pub fn configured_developer_instructions_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text,
        DEVELOPER_INSTRUCTIONS_PRESENT_MARKER,
        DEVELOPER_INSTRUCTIONS_REMOVED_MARKER,
    )
}

pub fn multi_agent_usage_hint_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text.map(|text| {
            format!(
                "{text}\n\nTool availability does not authorize spawning agents. The delegation policy and applicable task restrictions govern whether delegation is allowed."
            )
        })
        .as_deref(),
        MULTI_AGENT_USAGE_HINT_PRESENT_MARKER,
        MULTI_AGENT_USAGE_HINT_REMOVED_MARKER,
    )
}
