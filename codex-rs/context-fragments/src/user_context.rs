//! Context recognized in user-role history. Rollback and visible event mapping
//! must agree on the wire format even when the producer lives in a higher crate.
use crate::AdditionalContextUserFragment;
use crate::ContextualUserFragment;
use crate::fragment::matches_marked_text;
use codex_protocol::items::parse_hook_prompt_fragment;
use codex_protocol::models::ContentItem;
use codex_protocol::protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG;
use codex_protocol::protocol::ENVIRONMENT_CONTEXT_OPEN_TAG;

pub type Markers = (&'static str, &'static str);

pub const INSTRUCTIONS: Markers = ("# AGENTS.md instructions", "</INSTRUCTIONS>");
pub const ENVIRONMENT: Markers = (ENVIRONMENT_CONTEXT_OPEN_TAG, ENVIRONMENT_CONTEXT_CLOSE_TAG);
pub const ENVIRONMENT_TIME: Markers = ("<environment_time>", "</environment_time>");
pub const SUBAGENTS: Markers = ("<subagents_context>", "</subagents_context>");
pub const SHELL_COMMAND: Markers = ("<user_shell_command>", "</user_shell_command>");
pub const TURN_ABORTED: Markers = ("<turn_aborted>", "</turn_aborted>");
pub const TASK_CAPSULE: Markers = ("<task_capsule_v1>", "</task_capsule_v1>");
pub const INTERNAL_CONTEXT: Markers = ("<codex_internal_context", "</codex_internal_context>");

// Only these fragments are eligible for startup-context handling during compaction.
const STARTUP: &[Markers] = &[
    INSTRUCTIONS,
    ENVIRONMENT,
    ENVIRONMENT_TIME,
    SUBAGENTS,
];
const RUNTIME: &[Markers] = &[
    SHELL_COMMAND,
    TURN_ABORTED,
    TASK_CAPSULE,
];

pub fn is_startup_contextual_user_fragment(part: &ContentItem) -> bool {
    matches!(part, ContentItem::InputText { text } if matches_any(STARTUP, text))
}

fn matches_any(markers: &[Markers], text: &str) -> bool {
    markers.iter().any(|&(open, close)| matches_marked_text(open, close, text))
}

/// The hook parser also uses this predicate after handling visible hooks itself.
pub fn is_standard_contextual_user_text(text: &str) -> bool {
    matches_any(STARTUP, text)
        || matches_any(RUNTIME, text)
        || AdditionalContextUserFragment::matches_text(text)
        || AdditionalContextUserFragment::matches_runtime_notice(text)
        || is_internal_context(text)
}

pub fn is_contextual_user_fragment(part: &ContentItem) -> bool {
    let ContentItem::InputText { text } = part else {
        return false;
    };
    is_standard_contextual_user_text(text) || parse_hook_prompt_fragment(text).is_some()
}

pub fn is_contextual_user_message_content(message: &[ContentItem]) -> bool {
    // A contextual fragment must not hide ordinary text or images in the same message.
    !message.is_empty() && message.iter().all(is_contextual_user_fragment)
}

pub fn is_internal_context(text: &str) -> bool {
    let text = text.trim();
    let (open, close) = INTERNAL_CONTEXT;
    let Some((source, body)) = text
        .strip_prefix(open)
        .and_then(|rest| rest.strip_prefix(" source=\""))
        .and_then(|rest| rest.split_once("\">"))
    else {
        return false;
    };
    is_valid_internal_context_source(source)
        && body
            .strip_suffix(close)
            .is_some_and(|body| !body.contains(open) && !body.contains(close))
}

pub fn is_valid_internal_context_source(source: &str) -> bool {
    let mut chars = source.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}
