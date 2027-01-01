//! Generic usage guidance and retraction for plugin tools.

use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;

use super::ContextualUserFragment;

const PLUGINS_GUIDANCE: &str = concat!(
    "\n## Plugins\nPlugins can contribute MCP tools; use the contributed capability, not the bundle. ",
    "App declarations are metadata only, not tools or permission. ",
    "Prefer a named plugin's relevant capability, loading or discovering it through its existing route when needed. ",
    "If unavailable, explain the limitation; use a fallback only if it preserves the requested source and scope.\n",
);
const PLUGINS_GUIDANCE_RETIRED: &str =
    "\n## Plugins\nPreviously provided plugin guidance no longer applies. The current model or available capabilities no longer supply it; do not assume earlier tools remain available.\n";

#[derive(Debug, Clone, PartialEq)]
pub struct AvailablePluginsInstructions;

#[derive(Debug, Clone, PartialEq)]
pub struct PluginsInstructionsUnavailable;

impl ContextualUserFragment for AvailablePluginsInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (
            PLUGINS_INSTRUCTIONS_OPEN_TAG,
            PLUGINS_INSTRUCTIONS_CLOSE_TAG,
        )
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(
            PLUGINS_GUIDANCE,
        )
    }
}

impl ContextualUserFragment for PluginsInstructionsUnavailable {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (
            PLUGINS_INSTRUCTIONS_OPEN_TAG,
            PLUGINS_INSTRUCTIONS_CLOSE_TAG,
        )
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(
            PLUGINS_GUIDANCE_RETIRED,
        )
    }
}

