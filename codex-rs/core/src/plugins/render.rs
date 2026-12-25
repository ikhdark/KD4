use crate::plugins::PluginCapabilitySummary;

const PLUGIN_CONNECTORS: &str =
    "- This plugin declares app connectors. Check the current app catalog for availability and authorization; the declaration alone grants neither.";
const PLUGIN_CAPABILITY_USE: &str =
    "Use relevant plugin capabilities only when available and authorized.";

// Manifest labels must stay inside a single inline code span.
fn breaks_inline_code(value: &str) -> bool {
    value.contains(['`', '\u{2028}', '\u{2029}']) || value.chars().any(char::is_control)
}

pub(crate) fn render_explicit_plugin_instructions(
    plugin: &PluginCapabilitySummary,
    available_mcp_servers: &[String],
) -> Option<String> {
    let display_name = if breaks_inline_code(&plugin.display_name) {
        &plugin.config_name
    } else {
        &plugin.display_name
    };
    let mut lines = vec![format!(
        "Capabilities from the `{}` plugin:",
        display_name
    )];

    if !available_mcp_servers.is_empty() {
        lines.push(format!(
            "- MCP servers from this plugin available in this session: {}.",
            available_mcp_servers
                .iter()
                .map(|server| format!("`{server}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if !plugin.app_connector_ids.is_empty() {
        lines.push(
            PLUGIN_CONNECTORS.to_string(),
        );
    }

    if lines.len() == 1 {
        return None;
    }

    lines.push(PLUGIN_CAPABILITY_USE.to_string());

    Some(lines.join("\n"))
}

