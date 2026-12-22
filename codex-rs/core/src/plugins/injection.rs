use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::PluginInstructions;
use crate::plugins::PluginCapabilitySummary;
use crate::plugins::render_explicit_plugin_instructions;
use codex_mcp::ResolvedMcpCatalog;
use codex_mcp::ToolInfo;
use codex_mcp::tool_is_model_visible;

#[derive(Default)]
struct AvailablePluginCapabilities {
    mcp_servers: Vec<String>,
}

pub(crate) fn build_plugin_injections(
    mentioned_plugins: &[PluginCapabilitySummary],
    mcp_tools: &[ToolInfo],
    mcp_server_catalog: &ResolvedMcpCatalog,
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

    let mut seen_server_names = HashSet::new();
    for tool in mcp_tools.iter().filter(|tool| tool_is_model_visible(tool)) {
        let name = tool.server_name.as_str();
        if !seen_server_names.insert(name) {
            continue;
        }
        let Some(server) = mcp_server_catalog.server(name) else {
            continue;
        };
        let Some(attribution) = server.source().plugin_attribution() else {
            continue;
        };
        if let Some(capabilities) = available_by_plugin.get_mut(attribution.plugin_id()) {
            capabilities.mcp_servers.push(name.to_owned());
        }
    }
    for capabilities in available_by_plugin.values_mut() {
        capabilities.mcp_servers.sort_unstable();
    }

    // Turn each explicit plugin mention into a developer hint that points the
    // model at the plugin's visible MCP servers.
    mentioned_plugins
        .iter()
        .filter_map(|plugin| {
            let capabilities = &available_by_plugin[plugin.config_name.as_str()];
            render_explicit_plugin_instructions(
                plugin,
                &capabilities.mcp_servers,
            )
            .map(PluginInstructions::new)
            .map(ContextualUserFragment::into)
        })
        .collect()
}

