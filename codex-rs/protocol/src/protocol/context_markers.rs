//! Defines the markers that wrap injected context in model input.

pub const ENVIRONMENT_CONTEXT_OPEN_TAG: &str = "<environment_context>";

pub const ENVIRONMENT_CONTEXT_CLOSE_TAG: &str = "</environment_context>";

pub const APPS_INSTRUCTIONS_OPEN_TAG: &str = "<apps_instructions>";

pub const APPS_INSTRUCTIONS_CLOSE_TAG: &str = "</apps_instructions>";

pub const PLUGINS_INSTRUCTIONS_OPEN_TAG: &str = "<plugins_instructions>";

pub const PLUGINS_INSTRUCTIONS_CLOSE_TAG: &str = "</plugins_instructions>";

pub const MULTI_AGENT_MODE_OPEN_TAG: &str = "<multi_agent_mode>";

pub const MULTI_AGENT_MODE_CLOSE_TAG: &str = "</multi_agent_mode>";

pub const USER_MESSAGE_BEGIN: &str = "## My request for Codex:";

/// Removes the model-context prefix from a user message before displaying it.
pub fn strip_user_message_prefix(text: &str) -> &str {
    let text = text.trim();
    if let Some(request) = text.strip_prefix(USER_MESSAGE_BEGIN) {
        return request.trim();
    }
    // Desktop/IDE wrappers put the request header on its own line after a
    // recognized context preamble. A quoted marker in ordinary prose is data.
    if text.starts_with("# Context from my IDE setup:")
        || text.starts_with("# Files mentioned by the user:")
    {
        for (offset, _) in text.match_indices(USER_MESSAGE_BEGIN) {
            if text[..offset].ends_with('\n')
                && let Some(request) = text[offset..].strip_prefix(USER_MESSAGE_BEGIN)
            {
                return request.trim();
            }
        }
    }
    text
}
