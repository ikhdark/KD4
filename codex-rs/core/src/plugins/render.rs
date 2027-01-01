//! Describe the tools and app metadata of an explicitly mentioned plugin.

use crate::plugins::PluginCapabilitySummary;

const PLUGIN_TOOL_SERVERS: &str = "- MCP servers from this plugin available in this session:";
const PLUGIN_RESOURCE_SERVERS: &str = "- MCP resources and URI templates can be listed through `mcp_resources` for:";
const PLUGIN_CONNECTORS: &str =
    "This plugin's app connector declarations are metadata only. They provide no tools or authorization.";
const PLUGIN_NO_TOOLS: &str = "No tools from this plugin are currently available.";
const PLUGIN_CAPABILITY_USE: &str =
    "Use relevant plugin capabilities only when available and authorized.";

// Manifest labels must stay inside a single inline code span.
fn breaks_inline_code(value: &str) -> bool {
    value.contains(['`', '\u{2028}', '\u{2029}']) || value.chars().any(char::is_control)
}

pub(crate) fn render_explicit_plugin_instructions(
    plugin: &PluginCapabilitySummary,
    tool_servers: &[&str],
    resource_servers: &[&str],
) -> Option<String> {
    let display_name = if breaks_inline_code(&plugin.display_name) {
        &plugin.config_name
    } else {
        &plugin.display_name
    };
    if tool_servers.is_empty() && resource_servers.is_empty() {
        return (!plugin.app_connector_ids.is_empty())
            .then(|| format!("`{display_name}`: {PLUGIN_CONNECTORS} {PLUGIN_NO_TOOLS}"));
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
    if !plugin.app_connector_ids.is_empty() {
        lines.push(format!("- {PLUGIN_CONNECTORS}"));
    }
    lines.push(PLUGIN_CAPABILITY_USE.to_string());
    Some(lines.join("\n"))
}

