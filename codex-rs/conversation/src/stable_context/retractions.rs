//! Owns when an earlier delivery must be withdrawn.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::PersonalitySpecInstructions;
use crate::context::world_state::EnvironmentTimeState;
use crate::stable_context::DEVELOPER_INSTRUCTIONS_REMOVED_MARKER;
use crate::stable_context::ENVIRONMENT_REMOVED;
use crate::stable_context::MULTI_AGENT_USAGE_HINT_REMOVED_MARKER;
use crate::stable_context::PERMISSIONS_REMOVED;
use crate::stable_context::SUBAGENTS_REMOVED;
use crate::stable_context::StableContextSlot;
use crate::stable_context::classification::StablePayload;
use crate::stable_context::item_sections::StableItemState;
use crate::stable_context::item_sections::classify_stable_item;
use crate::stable_context::item_sections::stable_item_signature;
use crate::stable_context::mark_trusted_stable_context_item;
use crate::stable_context::turn_contribution_removal;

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

/// Removal markers that would retract a slot `history` currently represents as
/// present. Any other lone removal marker retracts nothing and is noise.
pub fn retractable_markers(history: &[ResponseItem]) -> Vec<&'static str> {
    let mut slots = [
        (StableContextSlot::DeveloperInstructions, DEVELOPER_INSTRUCTIONS_REMOVED_MARKER, None),
        (StableContextSlot::MultiAgentUsageHint, MULTI_AGENT_USAGE_HINT_REMOVED_MARKER, None),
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
            StableItemState::Ambiguous(kinds, _) => {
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
            StableItemState::Ambiguous(kinds, _) => ambiguous.extend(kinds),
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
