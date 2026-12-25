//! Owns the marker-plus-payload sections for developer instructions or the usage hint.

use codex_protocol::agent_execution_guidance;

use crate::stable_context::DEVELOPER_INSTRUCTIONS_PRESENT_MARKER;
use crate::stable_context::DEVELOPER_INSTRUCTIONS_REMOVED_MARKER;
use crate::stable_context::MULTI_AGENT_USAGE_HINT_PRESENT_MARKER;
use crate::stable_context::MULTI_AGENT_USAGE_HINT_REMOVED_MARKER;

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

pub fn configured_developer_instructions_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text,
        DEVELOPER_INSTRUCTIONS_PRESENT_MARKER,
        DEVELOPER_INSTRUCTIONS_REMOVED_MARKER,
    )
}

pub fn multi_agent_usage_hint_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text.map(agent_execution_guidance::with_authority_notice)
            .as_deref(),
        MULTI_AGENT_USAGE_HINT_PRESENT_MARKER,
        MULTI_AGENT_USAGE_HINT_REMOVED_MARKER,
    )
}
