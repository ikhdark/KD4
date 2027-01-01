//! Explicit mentions use the same visible MCP attribution as general plugin guidance.

use std::collections::HashMap;
use std::time::Duration;

use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::PluginInstructions;
use crate::mcp::PluginCapability;
use crate::mcp::visible_plugin_servers;
use crate::plugins::MentionedPlugins;
use crate::plugins::render::AvailablePluginCapabilities;
use crate::plugins::render::breaks_inline_code;
use crate::plugins::render::render_explicit_plugin_instructions;
use crate::plugins::render::render_unusable_plugin_mention;
use crate::session::step_context::StepContext;
use crate::tools::ToolRouter;

/// A mention must not hold up the turn: whoever needs more asks for the listing.
const RESOURCE_PREVIEW_WAIT: Duration = Duration::from_secs(3);
const MAX_PREVIEWED_RESOURCES: usize = 20;
const MAX_PREVIEWED_RESOURCE_CHARS: usize = 200;

pub(crate) async fn build_plugin_injections(
    mentioned_plugins: &MentionedPlugins,
    step: &StepContext,
    router: &ToolRouter,
) -> Vec<ResponseItem> {
    if mentioned_plugins.is_empty() {
        return Vec::new();
    }

    let mut available_by_plugin = mentioned_plugins
        .usable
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
        for server in &capabilities.resource_servers {
            capabilities.resources.extend(resource_preview(step, server).await);
        }
        capabilities.resources.truncate(MAX_PREVIEWED_RESOURCES);
    }

    // Turn each explicit plugin mention into a developer hint that points the
    // model at the plugin's visible MCP servers, or says why there are none.
    mentioned_plugins
        .usable
        .iter()
        .map(|plugin| {
            render_explicit_plugin_instructions(
                plugin,
                &available_by_plugin[plugin.config_name.as_str()],
            )
        })
        .chain(mentioned_plugins.unusable.iter().map(render_unusable_plugin_mention))
        .map(PluginInstructions::new)
        .map(ContextualUserFragment::into)
        .collect()
}

/// The addresses on the first page of resources and templates of one server.
async fn resource_preview(step: &StepContext, server: &str) -> Vec<String> {
    let manager = step.mcp.manager();
    let listing = tokio::time::timeout(RESOURCE_PREVIEW_WAIT, async {
        tokio::join!(
            manager.list_resources(server, None),
            manager.list_resource_templates(server, None),
        )
    });
    let Ok((resources, templates)) = listing.await else {
        return Vec::new();
    };
    let resources = resources.map(|page| page.resources).unwrap_or_default();
    let templates = templates.map(|page| page.resource_templates).unwrap_or_default();
    resources
        .iter()
        .map(|resource| resource.uri.as_str())
        .chain(templates.iter().map(|template| template.uri_template.as_str()))
        .filter(|uri| uri.len() <= MAX_PREVIEWED_RESOURCE_CHARS && !breaks_inline_code(uri))
        .take(MAX_PREVIEWED_RESOURCES)
        .map(str::to_string)
        .collect()
}
