use std::collections::HashMap;
use std::collections::HashSet;

use codex_core_plugins::PluginLoadOutcome;
use codex_core_skills::SkillLoadOutcome;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::PluginInstructions;
use crate::plugins::PluginCapabilitySummary;
use crate::plugins::render_explicit_plugin_instructions;
use codex_mcp::McpServerSource;
use codex_mcp::ResolvedMcpCatalog;
use codex_mcp::ToolInfo;

#[derive(Default)]
struct AvailablePluginCapabilities<'a> {
    skill_namespace: Option<&'a str>,
    mcp_servers: Vec<String>,
}

pub(crate) fn build_plugin_injections(
    mentioned_plugins: &[PluginCapabilitySummary],
    mcp_tools: &[ToolInfo],
    mcp_server_catalog: &ResolvedMcpCatalog,
    loaded_plugins: &PluginLoadOutcome,
    skill_catalog: &SkillLoadOutcome,
) -> Vec<ResponseItem> {
    if mentioned_plugins.is_empty() {
        return Vec::new();
    }

    let mut available_by_plugin = mentioned_plugins
        .iter()
        .map(|plugin| {
            (
                plugin.config_name.as_str(),
                AvailablePluginCapabilities::default(),
            )
        })
        .collect::<HashMap<_, _>>();

    // The package summary includes provisional skill discovery (even failures).
    // The merged skill catalog owns final path deduplication and enablement.
    let skill_namespaces = loaded_plugins
        .plugins()
        .iter()
        .filter(|plugin| plugin.is_active())
        .filter_map(|plugin| {
            Some((
                plugin.config_name.as_str(),
                plugin.plugin_namespace.as_deref()?,
            ))
        })
        .filter(|(plugin_id, _)| available_by_plugin.contains_key(plugin_id))
        .collect::<HashMap<_, _>>();
    if !skill_namespaces.is_empty() {
        for (skill, enabled) in skill_catalog.skills_with_enabled() {
            if enabled
                && let Some(plugin_id) = skill.plugin_id.as_deref()
                && let Some(&namespace) = skill_namespaces.get(plugin_id)
                && skill
                    .name
                    .strip_prefix(namespace)
                    .is_some_and(|suffix| suffix.starts_with(':'))
                && let Some(capabilities) = available_by_plugin.get_mut(plugin_id)
            {
                capabilities.skill_namespace = Some(namespace);
            }
        }
    }

    let mut seen_server_names = HashSet::new();
    for name in mcp_tools.iter().map(|tool| tool.server_name.as_str()) {
        if !seen_server_names.insert(name) {
            continue;
        }
        let Some(server) = mcp_server_catalog.server(name) else {
            continue;
        };
        let attribution = match server.source() {
            McpServerSource::Plugin(attribution) | McpServerSource::SelectedPlugin(attribution) => {
                attribution
            }
            McpServerSource::Config | McpServerSource::Extension { .. } => continue,
        };
        if let Some(capabilities) = available_by_plugin.get_mut(attribution.plugin_id()) {
            capabilities.mcp_servers.push(name.to_owned());
        }
    }
    for capabilities in available_by_plugin.values_mut() {
        capabilities.mcp_servers.sort_unstable();
    }

    // Turn each explicit plugin mention into a developer hint that points the
    // model at the plugin's visible MCP servers and skill prefix.
    mentioned_plugins
        .iter()
        .filter_map(|plugin| {
            let capabilities = &available_by_plugin[plugin.config_name.as_str()];
            render_explicit_plugin_instructions(
                plugin,
                capabilities.skill_namespace,
                &capabilities.mcp_servers,
            )
            .map(PluginInstructions::new)
            .map(ContextualUserFragment::into)
        })
        .collect()
}

