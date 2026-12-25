//! Owns the recognition of AGENTS.md deliveries that history still contains.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::INSTRUCTIONS_BODY_OPEN;
use crate::context::UserInstructions;
use super::AgentsMdSnapshot;
use super::AgentsMdState;
use super::REPLACEMENT_NOTICE;
use super::instruction_body;
use super::updates::parse_update;

pub(super) fn retains_full_instructions(previous: &AgentsMdSnapshot, retained: &str) -> bool {
    // The native renderer owns scope encoding and framing. Render only the
    // empty frame, then compare the retained body without copying ordinary text.
    let frame = UserInstructions {
        directory: previous.directory.clone(),
        text: String::new(),
    }
    .render();
    let Some((header, suffix)) = frame.split_once(INSTRUCTIONS_BODY_OPEN) else {
        return false;
    };
    let Some(actual) = retained
        .strip_prefix(header)
        .and_then(|text| text.strip_prefix(INSTRUCTIONS_BODY_OPEN))
        .and_then(|text| text.strip_suffix(suffix))
    else {
        return false;
    };
    let expected = instruction_body(previous).unwrap_or(AgentsMdState::REMOVAL_NOTICE);
    let expected_rendered;
    let expected = if UserInstructions::escaped_text_len(expected) == expected.len() {
        expected
    } else {
        // Embedded markup must match the exact bytes as encoded at delivery.
        expected_rendered = UserInstructions {
            directory: None,
            text: expected.to_owned(),
        }
        .render();
        let Some((_, body)) = expected_rendered.split_once(INSTRUCTIONS_BODY_OPEN) else {
            return false;
        };
        let Some(body) = body.strip_suffix(suffix) else {
            return false;
        };
        body
    };
    actual == expected
        || actual
            .strip_prefix(REPLACEMENT_NOTICE)
            .and_then(|body| body.strip_prefix("\n\n"))
            == Some(expected)
}

pub(super) fn is_substantive_delivery(role: &str, text: &str) -> bool {
    role == "user"
        && ((UserInstructions::matches_text(text)
            && !text.contains(UserInstructions::LEGACY_OBSERVATION_BODY))
            || parse_update(text).is_some())
}

pub(super) fn retained_parts(items: &[ResponseItem]) -> impl DoubleEndedIterator<Item = (usize, &str, &str)> {
    items.iter().enumerate().filter_map(|(index, item)| match item {
        ResponseItem::Message { role, content, .. } if matches!(role.as_str(), "user" | "developer") => {
            Some((index, role.as_str(), content))
        }
        _ => None,
    }).flat_map(|(index, role, content)| {
        content.iter().filter_map(move |part| match part {
            ContentItem::InputText { text } => Some((index, role, text.as_str())),
            _ => None,
        })
    })
}

/// Substantive deliveries in history order, with their item index: complete
/// bodies (not freshness-only notices) and line diffs.
pub(super) fn retained_deliveries(items: &[ResponseItem]) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    retained_parts(items).filter_map(|(index, role, text)| {
        is_substantive_delivery(role, text).then_some((index, text))
    })
}
