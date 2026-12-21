use super::DEVELOPER_INSTRUCTIONS_PRESENT_MARKER;
use super::DEVELOPER_INSTRUCTIONS_REMOVED_MARKER;
use super::ENVIRONMENT_REMOVED;
use super::MULTI_AGENT_USAGE_HINT_PRESENT_MARKER;
use super::MULTI_AGENT_USAGE_HINT_REMOVED_MARKER;
use super::PERMISSIONS_REMOVED;
use super::REPOSITORY_CLOSE_TAG;
use super::REPOSITORY_OPEN_TAG;
use super::ROOT_COORDINATOR_PREFIX;
use super::ROOT_ORCHESTRATION_CLOSE_TAG;
use super::ROOT_ORCHESTRATION_OPEN_TAG;
use super::SKILL_CATALOG_REMOVED;
use super::SKILL_USAGE_REMOVED;
use super::StableContextKind;
use super::StableContextSlot;
use super::SUBAGENTS_REMOVED;
use codex_context_fragments::user_context;
use codex_context_fragments::user_context::Markers;
use codex_protocol::protocol::APPS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;
use crate::context::ContextualUserFragment;
use crate::context::ModelSwitchInstructions;
use crate::context::PermissionsInstructions;
use crate::context::PersonalitySpecInstructions;
use crate::context::SkillsUsageInstructions;
use crate::context::UserInstructions;
use crate::context::desktop_instructions;
use crate::context::world_state::EnvironmentTimeState;

const USER_WRAPPERS: &[(Markers, StableContextSlot)] = &[
    (user_context::ENVIRONMENT, StableContextSlot::Environment),
    (user_context::SUBAGENTS, StableContextSlot::Subagents),
    (user_context::TASK_STATE, StableContextSlot::TaskState),
    (user_context::RECOMMENDED_PLUGINS, StableContextSlot::RecommendedPlugins),
];

const CATALOG_WRAPPERS: &[(Markers, StableContextSlot)] = &[
    (user_context::SKILLS, StableContextSlot::SkillCatalog),
    (
        (EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG, EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG),
        StableContextSlot::ExtensionSkillCatalog,
    ),
    (
        (ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG, ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG),
        StableContextSlot::EnvironmentSkillCatalog,
    ),
];

fn developer_wrappers() -> impl Iterator<Item = (Markers, StableContextSlot)> {
    [
        ((ROOT_ORCHESTRATION_OPEN_TAG, ROOT_ORCHESTRATION_CLOSE_TAG), StableContextSlot::RootCoordinator),
        (SkillsUsageInstructions::type_markers(), StableContextSlot::SkillUsage),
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
        && let Some(rest) = text.strip_prefix("<turn_context_contribution index=\"")
        && let Some((index, suffix)) = rest.split_once('"')
        && let Ok(index) = index.parse::<usize>()
    {
        let payload = if suffix == " state=\"removed\" />" {
            StablePayload::Removed
        } else if suffix.starts_with(">\n") && suffix.ends_with("\n</turn_context_contribution>") {
            StablePayload::Inline
        } else {
            return None;
        };
        return Some(StableTextClassification {
            slot: StableContextSlot::TurnContribution(index),
            payload,
        });
    }
    if role == "user"
        && marked(text, REPOSITORY_OPEN_TAG, REPOSITORY_CLOSE_TAG)
        && !text.contains(UserInstructions::LEGACY_OBSERVATION_BODY)
    {
        return Some(StableTextClassification::inline(
            StableContextSlot::Repository,
        ));
    }
    if matches!(role, "system" | "developer" | "user") && marked(text, user_context::SKILL.0, user_context::SKILL.1) {
        return Some(StableTextClassification::inline(
            StableContextSlot::SelectedSkill,
        ));
    }
    if role == "user" {
        // Time uses the stricter single-fragment grammar, unlike the legacy envelopes.
        if EnvironmentTimeState::matches_text(text) {
            return Some(StableTextClassification::inline(StableContextSlot::EnvironmentTime));
        }
        for &((open, close), slot) in USER_WRAPPERS {
            if marked(text, open, close) {
                return Some(StableTextClassification::inline(slot));
            }
        }
    }
    // Catalog authority changed from policy to discovery data. Recognize old
    // developer records only to retire them when the new user catalog arrives.
    if matches!(role, "user" | "developer") {
        for &((open, close), slot) in CATALOG_WRAPPERS {
            if marked(text, open, close) {
                return Some(StableTextClassification::inline(slot));
            }
        }
    }
    if role != "developer" {
        return None;
    }
    let trimmed = text.trim();
    for (marker, slot) in [
        (SKILL_CATALOG_REMOVED, StableContextSlot::SkillCatalog),
        (SKILL_USAGE_REMOVED, StableContextSlot::SkillUsage),
    ] {
        if trimmed == marker {
            return Some(StableTextClassification {
                slot,
                payload: StablePayload::Removed,
            });
        }
    }
    if marked(text, REPOSITORY_OBSERVATION.0, REPOSITORY_OBSERVATION.1) {
        return Some(StableTextClassification::inline(
            StableContextSlot::RepositoryObservation,
        ));
    }
    if trimmed == DEVELOPER_INSTRUCTIONS_PRESENT_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::DeveloperInstructions,
            payload: StablePayload::FollowingText,
        });
    }
    if trimmed == DEVELOPER_INSTRUCTIONS_REMOVED_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::DeveloperInstructions,
            payload: StablePayload::Removed,
        });
    }
    if trimmed == MULTI_AGENT_USAGE_HINT_PRESENT_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::MultiAgentUsageHint,
            payload: StablePayload::FollowingText,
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

// A legacy freshness notice has the repository envelope, but neither replaces
// the instruction body nor makes other repository fragments ambiguous.
pub(super) fn is_legacy_repository_observation(role: &str, text: &str) -> bool {
    if role != "user" {
        return false;
    }
    let Some(envelope) = text
        .trim()
        .strip_prefix(REPOSITORY_OPEN_TAG)
        .and_then(|text| text.strip_suffix(UserInstructions::LEGACY_OBSERVATION_BODY))
        .and_then(|text| text.strip_suffix("\n\n"))
    else {
        return false;
    };
    let heading = if let Some((heading, observation)) =
        envelope.split_once("\n\n<AGENTS_MD_OBSERVATION>\n")
    {
        let Some(observation) = observation.strip_suffix("\n</AGENTS_MD_OBSERVATION>") else {
            return false;
        };
        if observation.contains(['<', '>']) {
            return false;
        }
        heading
    } else {
        envelope
    };
    heading.is_empty()
        || heading.strip_prefix(" for ").is_some_and(|directory| {
            !directory.is_empty() && !directory.contains(['<', '>'])
        })
}

pub(super) fn known_open_marker_kind(text: &str) -> Option<StableContextKind> {
    // Recognize incomplete or wrong-role wrappers without granting them authority.
    let text = text.trim_start();
    USER_WRAPPERS
        .iter()
        .chain(CATALOG_WRAPPERS)
        .copied()
        .chain(developer_wrappers())
        .map(|((open, _), slot)| (open, slot.kind()))
        .chain([
            (REPOSITORY_OPEN_TAG, StableContextKind::Repository),
            (user_context::SKILL.0, StableContextKind::SelectedSkill),
            (user_context::ENVIRONMENT_TIME.0, StableContextKind::Environment),
            (REPOSITORY_OBSERVATION.0, StableContextKind::RepositoryObservation),
            ("<configured_developer_instructions", StableContextKind::DeveloperInstructions),
            ("<turn_context_contribution", StableContextKind::TurnContribution),
            ("<multi_agent_usage_hint", StableContextKind::MultiAgentUsageHint),
        ])
        .find_map(|(marker, kind)| text.starts_with(marker).then_some(kind))
}

fn marked(text: &str, open: &str, close: &str) -> bool {
    let text = text.trim();
    text.starts_with(open) && text.ends_with(close)
}
