//! Defines the markers that wrap injected context in model input.

const IDE_CONTEXT_HEADING: &str = "# Context from my IDE setup:";
const MENTIONED_FILES_HEADING: &str = "# Files mentioned by the user:";

pub const ENVIRONMENT_CONTEXT_OPEN_TAG: &str = "<environment_context>";

pub const ENVIRONMENT_CONTEXT_CLOSE_TAG: &str = "</environment_context>";

pub const APPS_INSTRUCTIONS_OPEN_TAG: &str = "<apps_instructions>";

pub const APPS_INSTRUCTIONS_CLOSE_TAG: &str = "</apps_instructions>";

pub const PLUGINS_INSTRUCTIONS_OPEN_TAG: &str = "<plugins_instructions>";

pub const PLUGINS_INSTRUCTIONS_CLOSE_TAG: &str = "</plugins_instructions>";

pub const MULTI_AGENT_MODE_OPEN_TAG: &str = "<multi_agent_mode>";

pub const MULTI_AGENT_MODE_CLOSE_TAG: &str = "</multi_agent_mode>";

pub const USER_MESSAGE_BEGIN: &str = "## My request for Codex:";
/// The header that Desktop writes now. Only a wrapper makes it one, because people write it too.
const WRAPPED_MESSAGE_BEGIN_SHORT: &str = "## My request:";
const WRAPPED_MESSAGE_BEGIN: &str = "## My request";

/// Removes the model-context prefix from a user message before displaying it.
pub fn strip_user_message_prefix(text: &str) -> &str {
    let text = text.trim();
    if let Some(request) = text.strip_prefix(USER_MESSAGE_BEGIN) {
        return request.trim();
    }
    // Desktop/IDE wrappers put the request header on its own line after a
    // recognized context preamble. A quoted marker in ordinary prose is data.
    if text.starts_with(IDE_CONTEXT_HEADING)
        || text.starts_with(MENTIONED_FILES_HEADING)
    {
        for (offset, _) in text.match_indices(WRAPPED_MESSAGE_BEGIN) {
            let request = [USER_MESSAGE_BEGIN, WRAPPED_MESSAGE_BEGIN_SHORT]
                .iter()
                .find_map(|marker| text[offset..].strip_prefix(marker));
            if text[..offset].ends_with('\n')
                && let Some(request) = request
            {
                return request.trim();
            }
        }
    }
    text
}
