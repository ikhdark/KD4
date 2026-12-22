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
use crate::context::UserInstructions;
use crate::context::desktop_instructions;
use crate::context::world_state::EnvironmentTimeState;

pub(super) fn retired_selection(text: &str) -> bool {
    marked(text, "<skill>", "</skill>")
}

// Match complete legacy host fragments, never substrings in ordinary prose.
pub(super) fn retired_instructions(text: &str) -> bool {
    const RETIRED: &[Markers] = &[
        ("<skills_instructions>", "</skills_instructions>"),
        ("<skills_usage_instructions>", "</skills_usage_instructions>"),
        ("<extension_skills_instructions>", "</extension_skills_instructions>"),
        ("<environment_skills_instructions>", "</environment_skills_instructions>"),
        ("<environment_skills_discovery>", "</environment_skills_discovery>"),
        ("<environment_skills_partial>", "</environment_skills_partial>"),
        ("<skill_dependency_availability>", "</skill_dependency_availability>"),
    ];
    retired_selection(text) || matches!(
        text.trim(),
        r#"<skills_instructions state="removed" />"# | r#"<skills_usage_instructions state="removed" />"#
    ) || RETIRED.iter().any(|&(open, close)| marked(text, open, close))
}

pub(super) fn retired_developer_notice(text: &str) -> bool {
    if text == "Selected skill resolution is incomplete. No selected skill instructions from this attempt were admitted. Do not substitute a host-only match for an unresolved or ambiguous merged selection; discover and read the intended source before following it." {
        return true;
    }
    // The skills extension supplied a developer capability. Match exactly
    // one host-rendered contribution, not a quote in another source's body.
    let Some(rest) = text.strip_prefix("<turn_context_contribution index=\"") else {
        return false;
    };
    let Some((index, body)) = rest.split_once("\">\nCurrent contribution for this source; replaces earlier values with the same index.\n") else {
        return false;
    };
    index.parse::<usize>().is_ok_and(|n| n.to_string() == index)
        && body.strip_suffix("\n</turn_context_contribution>").is_some_and(|body| {
            body.starts_with("<extension_skills_instructions>")
                && body.ends_with("</extension_skills_instructions>")
        })
}

// Explicit plugin hints were standalone developer fragments. Keep unrelated
// capabilities byte-for-byte; a skill-only hint has no remaining instruction.
pub(super) fn retired_plugin_hint(text: &str) -> Option<std::ops::Range<usize>> {
    fn inline(value: &str) -> bool {
        !value.contains(['`', '\u{2028}', '\u{2029}']) && !value.chars().any(char::is_control)
    }
    let (heading, rest) = text.split_once('\n')?;
    let label = heading.strip_prefix("Capabilities from the `")?.strip_suffix("` plugin:")?;
    let (hint, capabilities) = rest.split_once('\n')?;
    if !inline(label) || !(hint == "- This plugin supplies skills in the active skills catalog."
        || hint.strip_prefix("- Skills from this plugin are prefixed with `")
            .and_then(|value| value.strip_suffix(":`.")).is_some_and(inline))
    {
        return None;
    }
    let capabilities = capabilities.strip_suffix("Use relevant plugin capabilities only when available and authorized.")?;
    if capabilities.is_empty() {
        return Some(0..text.len());
    }
    let servers = capabilities.strip_suffix("- This plugin declares app connectors. Check the current app catalog for availability and authorization; the declaration alone grants neither.\n")
        .unwrap_or(capabilities);
    if !servers.is_empty() {
        let names = servers.strip_prefix("- MCP servers from this plugin available in this session: `")?.strip_suffix("`.\n")?;
        if !names.split("`, `").all(inline) {
            return None;
        }
    }
    Some(heading.len() + 1..heading.len() + hint.len() + 2)
}

const USER_WRAPPERS: &[(Markers, StableContextSlot)] = &[
    (user_context::ENVIRONMENT, StableContextSlot::Environment),
    (user_context::SUBAGENTS, StableContextSlot::Subagents),
    (user_context::TASK_STATE, StableContextSlot::TaskState),
    (user_context::RECOMMENDED_PLUGINS, StableContextSlot::RecommendedPlugins),
];

fn developer_wrappers() -> impl Iterator<Item = (Markers, StableContextSlot)> {
    [
        ((ROOT_ORCHESTRATION_OPEN_TAG, ROOT_ORCHESTRATION_CLOSE_TAG), StableContextSlot::RootCoordinator),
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
    if role != "developer" {
        return None;
    }
    let trimmed = text.trim();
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
        .copied()
        .chain(developer_wrappers())
        .map(|((open, _), slot)| (open, slot.kind()))
        .chain([
            (REPOSITORY_OPEN_TAG, StableContextKind::Repository),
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
