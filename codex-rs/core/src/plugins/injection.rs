//! Explicit mentions use the same visible MCP attribution as general plugin guidance.

use std::collections::HashMap;

use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::PluginInstructions;
use crate::mcp::PluginCapability;
use crate::mcp::visible_plugin_servers;
use crate::plugins::PluginCapabilitySummary;
use crate::plugins::render_explicit_plugin_instructions;
use crate::session::step_context::StepContext;
use crate::tools::ToolRouter;

#[derive(Default)]
struct AvailablePluginCapabilities<'a> {
    tool_servers: Vec<&'a str>,
    resource_servers: Vec<&'a str>,
}

pub(crate) async fn build_plugin_injections(
    mentioned_plugins: &[PluginCapabilitySummary],
    step: &StepContext,
    router: &ToolRouter,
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

    for (plugin_id, name, capability) in visible_plugin_servers(step, router).await {
        if let Some(capabilities) = available_by_plugin.get_mut(plugin_id) {
            match capability {
                PluginCapability::Tools => capabilities.tool_servers.push(name),
                PluginCapability::Resources => capabilities.resource_servers.push(name),
            }
        }
    }
    for capabilities in available_by_plugin.values_mut() {
        capabilities.tool_servers.sort_unstable();
        capabilities.resource_servers.sort_unstable();
    }

    // Turn each explicit plugin mention into a developer hint that points the
    // model at the plugin's visible MCP servers.
    mentioned_plugins
        .iter()
        .filter_map(|plugin| {
            let capabilities = &available_by_plugin[plugin.config_name.as_str()];
            render_explicit_plugin_instructions(
                plugin,
                &capabilities.tool_servers,
                &capabilities.resource_servers,
            )
            .map(PluginInstructions::new)
            .map(ContextualUserFragment::into)
        })
        .collect()
}

