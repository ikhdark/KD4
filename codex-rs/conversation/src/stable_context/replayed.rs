//! Owns the removal of retired host fragments from replayed history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use super::classification;
use super::item_identity::is_trusted_stable_context_item;
use codex_context_fragments::user_context::Markers;
use crate::stable_context::classification::marked;

const SAVED_EXTENSION_SKILLS_OPEN: &str = "<extension_skills_instructions>";
const SAVED_EXTENSION_SKILLS_CLOSE: &str = "</extension_skills_instructions>";
const SAVED_SKILL_SELECTION_INCOMPLETE: &str =
    "Selected skill resolution is incomplete. No selected skill instructions from this attempt were admitted. Do not substitute a host-only match for an unresolved or ambiguous merged selection; discover and read the intended source before following it.";
/// Frozen: the plugin hint of saved sessions, from the time it still listed skills.
const SAVED_PLUGIN_HINT_OPEN: &str = "Capabilities from the `";
const SAVED_PLUGIN_HINT_OPEN_END: &str = "` plugin:";
const SAVED_PLUGIN_SKILLS_LISTED: &str =
    "- This plugin supplies skills in the active skills catalog.";
const SAVED_PLUGIN_SKILL_PREFIX: &str = "- Skills from this plugin are prefixed with `";
const SAVED_PLUGIN_SERVERS: &str = "- MCP servers from this plugin available in this session: `";
const SAVED_PLUGIN_CONNECTORS: &str =
    "- This plugin declares app connectors. Check the current app catalog for availability and authorization; the declaration alone grants neither.\n";
const SAVED_PLUGIN_HINT_CLOSE: &str =
    "Use relevant plugin capabilities only when available and authorized.";

// The contribution envelope as older builds saved it around skill instructions.
// Independent of today's wording: a new wording must not lose these records.
const SAVED_SKILLS_CONTRIBUTION_OPEN: &str = "<turn_context_contribution index=\"";
const SAVED_SKILLS_CONTRIBUTION_PREAMBLE: &str = "\">\nCurrent contribution for this source; replaces earlier values with the same index.\n";
const SAVED_SKILLS_CONTRIBUTION_CLOSE: &str = "\n</turn_context_contribution>";

fn all_retired_text(content: &[ContentItem], retired: fn(&str) -> bool) -> bool {
    !content.is_empty()
        && content.iter().all(|part| {
            matches!(part, ContentItem::InputText { text } if retired(text))
        })
}

pub(crate) fn is_retired_user_context(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "user" && is_trusted_stable_context_item(item)
            && all_retired_text(content, classification::retired_instructions))
}

/// Old histories counted only trusted, all-selection system messages. Convert
/// those before normal history admission rejects system messages, not after
/// generation end positions have already been checked.
pub fn replayed_system_item(item: &ResponseItem) -> std::borrow::Cow<'_, ResponseItem> {
    if let ResponseItem::Message { role, content, id, phase, internal_chat_message_metadata_passthrough } = item
        && role == "system"
        && is_trusted_stable_context_item(item)
        && all_retired_text(content, classification::retired_selection)
    {
        return std::borrow::Cow::Owned(ResponseItem::Message {
            id: id.clone(),
            role: "developer".into(),
            content: Vec::new(),
            phase: phase.clone(),
            internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough.clone(),
        });
    }
    std::borrow::Cow::Borrowed(item)
}

/// Project only host-authored historical fragments out of reconstructed
/// context. A paired payload belongs to its marker even if it resembles XML.
pub fn retire_replayed_instructions(item: &mut ResponseItem) {
    if !is_trusted_stable_context_item(item) {
        return;
    }
    let ResponseItem::Message { role, content, .. } = item else {
        return;
    };
    if !matches!(role.as_str(), "user" | "developer") || content.is_empty() {
        return;
    }
    let mut payload = false;
    content.retain_mut(|part| {
        let protected = std::mem::take(&mut payload);
        let ContentItem::InputText { text } = part else {
            return true;
        };
        if protected {
            return true;
        }
        if role == "developer" {
            payload = classification::following_text_slot(text).is_some();
            if classification::retired_developer_notice(text) {
                return false;
            }
            if let Some(range) = classification::retired_plugin_hint(text) {
                text.replace_range(range, "");
                return !text.is_empty();
            }
        }
        !classification::retired_instructions(text)
    });
    // An empty trusted developer message holds its canonical index without
    // acting as a user turn, search anchor, or executable instruction.
    if content.is_empty() {
        *role = "developer".into();
    }
}

pub(crate) fn is_empty_replayed_context(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "developer" && content.is_empty() && is_trusted_stable_context_item(item))
}

pub(in crate::stable_context) fn retired_selection(text: &str) -> bool {
    marked(text, "<skill>", "</skill>")
}

// Match complete legacy host fragments, never substrings in ordinary prose.
pub(in crate::stable_context) fn retired_instructions(text: &str) -> bool {
    const RETIRED: &[Markers] = &[
        ("<skills_instructions>", "</skills_instructions>"),
        ("<skills_usage_instructions>", "</skills_usage_instructions>"),
        (SAVED_EXTENSION_SKILLS_OPEN, SAVED_EXTENSION_SKILLS_CLOSE),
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

pub(in crate::stable_context) fn retired_developer_notice(text: &str) -> bool {
    if text == SAVED_SKILL_SELECTION_INCOMPLETE {
        return true;
    }
    // The skills extension supplied a developer capability. Match exactly
    // one host-rendered contribution, not a quote in another source's body.
    let Some(rest) = text.strip_prefix(SAVED_SKILLS_CONTRIBUTION_OPEN) else {
        return false;
    };
    let Some((index, body)) = rest.split_once(SAVED_SKILLS_CONTRIBUTION_PREAMBLE) else {
        return false;
    };
    index.parse::<usize>().is_ok_and(|n| n.to_string() == index)
        && body.strip_suffix(SAVED_SKILLS_CONTRIBUTION_CLOSE).is_some_and(|body| {
            body.starts_with(SAVED_EXTENSION_SKILLS_OPEN)
                && body.ends_with(SAVED_EXTENSION_SKILLS_CLOSE)
        })
}

// Explicit plugin hints were standalone developer fragments. Keep unrelated
// capabilities byte-for-byte; a skill-only hint has no remaining instruction.
pub(in crate::stable_context) fn retired_plugin_hint(text: &str) -> Option<std::ops::Range<usize>> {
    fn inline(value: &str) -> bool {
        !value.contains(['`', '\u{2028}', '\u{2029}']) && !value.chars().any(char::is_control)
    }
    let (heading, rest) = text.split_once('\n')?;
    let label = heading.strip_prefix(SAVED_PLUGIN_HINT_OPEN)?.strip_suffix(SAVED_PLUGIN_HINT_OPEN_END)?;
    let (hint, capabilities) = rest.split_once('\n')?;
    if !inline(label) || !(hint == SAVED_PLUGIN_SKILLS_LISTED
        || hint.strip_prefix(SAVED_PLUGIN_SKILL_PREFIX)
            .and_then(|value| value.strip_suffix(":`.")).is_some_and(inline))
    {
        return None;
    }
    let capabilities = capabilities.strip_suffix(SAVED_PLUGIN_HINT_CLOSE)?;
    if capabilities.is_empty() {
        return Some(0..text.len());
    }
    let servers = capabilities.strip_suffix(SAVED_PLUGIN_CONNECTORS)
        .unwrap_or(capabilities);
    if !servers.is_empty() {
        let names = servers.strip_prefix(SAVED_PLUGIN_SERVERS)?.strip_suffix("`.\n")?;
        if !names.split("`, `").all(inline) {
            return None;
        }
    }
    Some(heading.len() + 1..heading.len() + hint.len() + 2)
}
