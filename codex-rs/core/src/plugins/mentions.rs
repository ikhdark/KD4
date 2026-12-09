use std::collections::HashSet;

use codex_protocol::user_input::UserInput;

use crate::PLUGIN_TEXT_MENTION_SIGIL;
use crate::injection::ToolMentionKind;
use crate::injection::extract_tool_mentions_with_sigil;
use crate::injection::plugin_config_name_from_path;
use crate::injection::tool_kind_for_path;

use super::PluginCapabilitySummary;

/// Collect explicit structured or linked `plugin://...` mentions.
pub(crate) fn collect_explicit_plugin_mentions(
    input: &[UserInput],
    plugins: &[PluginCapabilitySummary],
) -> Vec<PluginCapabilitySummary> {
    if plugins.is_empty() {
        return Vec::new();
    }

    let mut mentioned_config_names = HashSet::new();
    let mut collect_path = |path: &str| {
        if tool_kind_for_path(path) == ToolMentionKind::Plugin
            && let Some(config_name) = plugin_config_name_from_path(path)
        {
            mentioned_config_names.insert(config_name.to_string());
        }
    };

    for item in input {
        match item {
            UserInput::Text { text, .. } => {
                // Plugin plaintext links use `@`, not the default `$` tool sigil.
                for path in
                    extract_tool_mentions_with_sigil(text, PLUGIN_TEXT_MENTION_SIGIL).paths()
                {
                    collect_path(path);
                }
            }
            UserInput::Mention { path, .. } => collect_path(path),
            _ => {}
        }
    }

    if mentioned_config_names.is_empty() {
        return Vec::new();
    }

    let mut mentioned_plugins: Vec<_> = plugins
        .iter()
        .filter(|plugin| mentioned_config_names.contains(plugin.config_name.as_str()))
        .cloned()
        .collect();
    // Canonicalize the model-facing projection, not the execution or UI inventory.
    mentioned_plugins.sort_unstable_by(|left, right| left.config_name.cmp(&right.config_name));
    mentioned_plugins
}

