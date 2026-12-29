//! Classification of one text part into a stable slot.

use super::DEVELOPER_INSTRUCTIONS_PRESENT_MARKER;
use super::DEVELOPER_INSTRUCTIONS_REMOVED_MARKER;
use super::ENVIRONMENT_REMOVED;
use super::MULTI_AGENT_USAGE_HINT_PRESENT_MARKER;
use super::MULTI_AGENT_USAGE_HINT_REMOVED_MARKER;
use super::PERMISSIONS_REMOVED;
use super::REPOSITORY_CLOSE_TAG;
use super::REPOSITORY_OPEN_TAG;
use super::ROOT_COORDINATOR_PREFIX;
use super::StableContextKind;
use super::StableContextSlot;
use super::SUBAGENTS_REMOVED;
use codex_context_fragments::user_context;
use codex_context_fragments::user_context::Markers;
use codex_protocol::protocol::APPS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;
use crate::context::ContextualUserFragment;
use crate::context::ModelSwitchInstructions;
use crate::context::PermissionsInstructions;
use crate::context::PersonalitySpecInstructions;
use crate::context::desktop_instructions;
use crate::context::world_state::EnvironmentTimeState;
use crate::stable_context::turn_contribution;
use crate::stable_context::turn_contribution::parse_turn_contribution;

const USER_WRAPPERS: &[(Markers, StableContextSlot)] = &[
    (user_context::ENVIRONMENT, StableContextSlot::Environment),
    (user_context::SUBAGENTS, StableContextSlot::Subagents),
];

fn developer_wrappers() -> impl Iterator<Item = (Markers, StableContextSlot)> {
    [
        ((APPS_INSTRUCTIONS_OPEN_TAG, APPS_INSTRUCTIONS_CLOSE_TAG), StableContextSlot::Apps),
        ((PLUGINS_INSTRUCTIONS_OPEN_TAG, PLUGINS_INSTRUCTIONS_CLOSE_TAG), StableContextSlot::Plugins),
        (PermissionsInstructions::type_markers(), StableContextSlot::Permissions),
        ((MULTI_AGENT_MODE_OPEN_TAG, MULTI_AGENT_MODE_CLOSE_TAG), StableContextSlot::MultiAgent),
        ((desktop_instructions::OPEN, desktop_instructions::CLOSE), StableContextSlot::AppContext),
        (ModelSwitchInstructions::type_markers(), StableContextSlot::ModelSwitch),
        (PersonalitySpecInstructions::type_markers(), StableContextSlot::Personality),
    ]
    .into_iter()
}

const REPOSITORY_OBSERVATION: Markers =
    crate::context::world_state::AgentsMdState::OBSERVATION_MARKERS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StablePayload {
    Inline,
    FollowingText,
    Removed,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct StableTextClassification {
    pub(super) slot: StableContextSlot,
    pub(super) payload: StablePayload,
}

impl StableTextClassification {
    const fn inline(slot: StableContextSlot) -> Self {
        Self {
            slot,
            payload: StablePayload::Inline,
        }
    }
}

/// The slot of a developer presence marker, which owns the next text part even
/// when that part resembles another fragment.
pub(super) fn following_text_slot(text: &str) -> Option<StableContextSlot> {
    match text.trim() {
        DEVELOPER_INSTRUCTIONS_PRESENT_MARKER => Some(StableContextSlot::DeveloperInstructions),
        MULTI_AGENT_USAGE_HINT_PRESENT_MARKER => Some(StableContextSlot::MultiAgentUsageHint),
        _ => None,
    }
}

pub(super) fn classify_stable_text(role: &str, text: &str) -> Option<StableTextClassification> {
    for (expected_role, marker, slot) in [
        (
            "developer",
            PERMISSIONS_REMOVED,
            StableContextSlot::Permissions,
        ),
        ("user", ENVIRONMENT_REMOVED, StableContextSlot::Environment),
        (
            "user",
            EnvironmentTimeState::REMOVED,
            StableContextSlot::EnvironmentTime,
        ),
        ("user", SUBAGENTS_REMOVED, StableContextSlot::Subagents),
    ] {
        if role == expected_role && text == marker {
            return Some(StableTextClassification {
                slot,
                payload: StablePayload::Removed,
            });
        }
    }

    if matches!(role, "developer" | "user")
        && let Some((index, payload)) = parse_turn_contribution(text)
    {
        return Some(StableTextClassification {
            slot: StableContextSlot::TurnContribution(index),
            payload,
        });
    }
    if role == "user"
        && marked(text, REPOSITORY_OPEN_TAG, REPOSITORY_CLOSE_TAG)
    {
        return Some(StableTextClassification::inline(
            StableContextSlot::Repository,
        ));
    }
    if role == "user" {
        // Time uses a stricter single-fragment grammar than the envelopes below.
        if EnvironmentTimeState::matches_text(text) {
            return Some(StableTextClassification::inline(StableContextSlot::EnvironmentTime));
        }
        for &((open, close), slot) in USER_WRAPPERS {
            if marked(text, open, close) {
                return Some(StableTextClassification::inline(slot));
            }
        }
    }
    if role != "developer" {
        return None;
    }
    let trimmed = text.trim();
    if marked(text, REPOSITORY_OBSERVATION.0, REPOSITORY_OBSERVATION.1) {
        return Some(StableTextClassification::inline(
            StableContextSlot::RepositoryObservation,
        ));
    }
    if let Some(slot) = following_text_slot(text) {
        return Some(StableTextClassification {
            slot,
            payload: StablePayload::FollowingText,
        });
    }
    if trimmed == DEVELOPER_INSTRUCTIONS_REMOVED_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::DeveloperInstructions,
            payload: StablePayload::Removed,
        });
    }
    if trimmed == MULTI_AGENT_USAGE_HINT_REMOVED_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::MultiAgentUsageHint,
            payload: StablePayload::Removed,
        });
    }
    if text.trim_start().starts_with(ROOT_COORDINATOR_PREFIX) {
        return Some(StableTextClassification::inline(
            StableContextSlot::RootCoordinator,
        ));
    }
    developer_wrappers().find_map(|((open, close), slot)| {
        marked(text, open, close).then_some(StableTextClassification::inline(slot))
    })
}

pub(super) fn known_open_marker_kind(text: &str) -> Option<StableContextKind> {
    // Recognize incomplete or wrong-role wrappers without granting them authority.
    let text = text.trim_start();
    USER_WRAPPERS
        .iter()
        .copied()
        .chain(developer_wrappers())
        .map(|((open, _), slot)| (open, slot.kind()))
        .chain([
            (REPOSITORY_OPEN_TAG, StableContextKind::Repository),
            (user_context::ENVIRONMENT_TIME.0, StableContextKind::Environment),
            (REPOSITORY_OBSERVATION.0, StableContextKind::RepositoryObservation),
            ("<configured_developer_instructions", StableContextKind::DeveloperInstructions),
            (turn_contribution::OPEN_MARKER, StableContextKind::TurnContribution),
            ("<multi_agent_usage_hint", StableContextKind::MultiAgentUsageHint),
        ])
        .find_map(|(marker, kind)| text.starts_with(marker).then_some(kind))
}

pub(super) fn marked(text: &str, open: &str, close: &str) -> bool {
    let text = text.trim();
    text.starts_with(open) && text.ends_with(close)
}
