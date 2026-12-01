use crate::plugins::PluginCapabilitySummary;

pub(crate) fn render_explicit_plugin_instructions(
    plugin: &PluginCapabilitySummary,
    skill_namespace: Option<&str>,
    available_mcp_servers: &[String],
    available_apps: &[String],
) -> Option<String> {
    let mut lines = vec![format!(
        "Capabilities from the `{}` plugin:",
        plugin.display_name
    )];

    if let Some(namespace) = skill_namespace {
        // The manifest name is not the validated config ID. Do not let it break
        // the inline code span or turn a single catalog hint into new lines.
        if namespace.contains(['`', '\u{2028}', '\u{2029}'])
            || namespace.chars().any(char::is_control)
        {
            lines.push("- This plugin supplies skills in the active skills catalog.".to_string());
        } else {
            lines.push(format!(
                "- Skills from this plugin are prefixed with `{namespace}:`."
            ));
        }
    }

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

    if !available_apps.is_empty() {
        lines.push(format!(
            "- Apps from this plugin available in this session: {}.",
            available_apps
                .iter()
                .map(|app| format!("`{app}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if lines.len() == 1 {
        return None;
    }

    lines.push("Use these plugin-associated capabilities to help solve the task.".to_string());

    Some(lines.join("\n"))
}

