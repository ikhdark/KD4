//! Describe what an explicitly mentioned plugin offers in this session, or why it offers nothing.

use crate::plugins::PluginCapabilitySummary;
use crate::plugins::mentions::UnusablePluginMention;

const PLUGIN_TOOL_SERVERS: &str = "- MCP servers from this plugin available in this session:";
const PLUGIN_RESOURCE_SERVERS: &str = "- MCP resources and URI templates can be listed through `mcp_resources` for:";
const PLUGIN_RESOURCES: &str = "- Its first resources and URI templates:";
const PLUGIN_CONNECTORS: &str =
    "This plugin's app connector declarations are metadata only. They provide no tools or authorization.";
const PLUGIN_NO_TOOLS: &str = "No tools from this plugin are currently available.";
const PLUGIN_SILENT_SERVERS: &str = "These MCP servers of it did not start, are switched off or expose no tools:";
const PLUGIN_CAPABILITY_USE: &str =
    "Use relevant plugin capabilities only when available and authorized.";

/// What one mentioned plugin makes visible in the current step.
#[derive(Default)]
pub(crate) struct AvailablePluginCapabilities<'a> {
    pub(crate) tool_servers: Vec<&'a str>,
    pub(crate) resource_servers: Vec<&'a str>,
    /// Addresses only. Titles and descriptions are the server's text, not ours.
    pub(crate) resources: Vec<String>,
}

// Labels from a plugin must stay inside a single inline code span.
pub(super) fn breaks_inline_code(value: &str) -> bool {
    value.contains(['`', '\u{2028}', '\u{2029}']) || value.chars().any(char::is_control)
}

pub(crate) fn render_unusable_plugin_mention(mention: &UnusablePluginMention) -> String {
    format!("`{}`: {PLUGIN_NO_TOOLS} Reason: {}.", mention.config_name, mention.reason)
}

pub(crate) fn render_explicit_plugin_instructions(
    plugin: &PluginCapabilitySummary,
    available: &AvailablePluginCapabilities<'_>,
) -> String {
    let display_name = if breaks_inline_code(&plugin.display_name) {
        &plugin.config_name
    } else {
        &plugin.display_name
    };
    let AvailablePluginCapabilities { tool_servers, resource_servers, resources } = available;
    if tool_servers.is_empty() && resource_servers.is_empty() {
        let mut parts = vec![format!("`{display_name}`:")];
        if !plugin.app_connector_ids.is_empty() {
            parts.push(PLUGIN_CONNECTORS.to_string());
        }
        parts.push(PLUGIN_NO_TOOLS.to_string());
        let servers = plugin
            .mcp_server_names
            .iter()
            .filter(|name| !breaks_inline_code(name))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !servers.is_empty() {
            parts.push(format!("{PLUGIN_SILENT_SERVERS} `{}`.", servers.join("`, `")));
        }
        return parts.join(" ");
    }

    let mut lines = vec![format!("Capabilities from the `{display_name}` plugin:")];
    for (label, servers) in [
        (PLUGIN_TOOL_SERVERS, tool_servers),
        (PLUGIN_RESOURCE_SERVERS, resource_servers),
    ] {
        if !servers.is_empty() {
            lines.push(format!("{label} `{}`.", servers.join("`, `")));
        }
    }
    if !resources.is_empty() {
        lines.push(format!("{PLUGIN_RESOURCES} `{}`.", resources.join("`, `")));
    }
    if !plugin.app_connector_ids.is_empty() {
        lines.push(format!("- {PLUGIN_CONNECTORS}"));
    }
    lines.push(PLUGIN_CAPABILITY_USE.to_string());
    lines.join("\n")
}
