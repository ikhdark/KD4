//! MCP runtime configuration and model-visible plugin attribution.

use std::collections::HashSet;
use std::sync::Arc;

use crate::config::Config;
use crate::session::step_context::StepContext;
use crate::tools::ToolRouter;
use crate::tools::handlers::ListMcpResourcesHandler;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolExposure;
use codex_core_plugins::PluginsManager;
use codex_mcp::McpConfig;
use codex_mcp::tool_is_model_visible;
use codex_tools::ToolName;

pub(crate) enum PluginCapability {
    Tools,
    Resources,
}

impl StepContext {
    pub(crate) fn needs_plugin_router(&self) -> bool {
        self.turn.model_info.include_plugin_usage_instructions && self.mcp.plugins_available()
    }
}

/// Attribute only registered, exposed capabilities from the same step's winning servers.
pub(crate) async fn visible_plugin_servers<'a>(
    step: &'a StepContext,
    router: &'a ToolRouter,
) -> impl Iterator<Item = (&'a str, &'a str, PluginCapability)> + 'a {
    let snapshot = step.mcp_tool_snapshot().await;
    let catalog = &step.mcp.config().mcp_server_catalog;
    let mut seen = HashSet::new();
    let tools = snapshot.tools.iter().filter_map(move |tool| {
        let name = tool.server_name.as_str();
        if seen.contains(name)
            || !tool_is_model_visible(tool)
            || !router.has_mcp_handler(&tool.canonical_tool_name())
        {
            return None;
        }
        seen.insert(name);
        Some((name, PluginCapability::Tools))
    });
    // The individual list/read handlers are hidden behind a native group.
    // A same-named extension or a worker's hidden dispatch target is not that group.
    let group = ToolName::plain("mcp_resources");
    let list_exposed = !snapshot.resource_servers.is_empty()
        && matches!(router.tool_exposure(&group), Some(ToolExposure::Direct | ToolExposure::Deferred))
        && router.registered_runtime(&group).is_some_and(|runtime| {
            let list = ListMcpResourcesHandler.tool_name();
            runtime.operation_routes().values().any(|name| name == &list)
        });
    let resources = snapshot.resource_servers.iter()
        .filter(move |_| list_exposed)
        .map(|name| (name.as_str(), PluginCapability::Resources));
    tools.chain(resources).filter_map(move |(name, capability)| {
        let plugin = catalog.server(name)?.source().plugin_attribution()?;
        Some((plugin.plugin_id(), name, capability))
    })
}

/// Keep host reloads typed until the session projects them.
#[derive(Clone)]
pub(crate) enum PendingMcpRefresh {
    Reload { refresh_id: String, config: Arc<Config> },
    Reproject { refresh_id: Option<String> },
    Capability,
}

impl From<(Option<String>, Config)> for PendingMcpRefresh {
    fn from((refresh_id, config): (Option<String>, Config)) -> Self {
        match refresh_id {
            Some(refresh_id) => Self::Reload { refresh_id, config: Arc::new(config) },
            // Lifecycle refreshes already published the typed config and hooks.
            None => Self::Reproject { refresh_id: None },
        }
    }
}

impl PendingMcpRefresh {
    pub(crate) fn refresh_id(&self) -> Option<String> {
        match self {
            Self::Reload { refresh_id, .. } => Some(refresh_id.clone()),
            Self::Reproject { refresh_id } => refresh_id.clone(),
            Self::Capability => None,
        }
    }
}

/// MCP configuration and capability availability derived from the same inputs.
pub(crate) struct McpRuntimeProjection {
    pub(crate) config: McpConfig,
    pub(crate) plugins_available: bool,
}

#[derive(Clone)]
pub struct McpManager {
    plugins_manager: Arc<PluginsManager>,
}

impl McpManager {
    pub fn new(plugins_manager: Arc<PluginsManager>) -> Self {
        Self { plugins_manager }
    }

    pub async fn runtime_config(&self, config: &Config) -> McpConfig {
        self.runtime_projection(config).await.config
    }

    pub(crate) async fn runtime_projection(&self, config: &Config) -> McpRuntimeProjection {
        let loaded_plugins = self
            .plugins_manager
            .plugins_for_mcp(&config.plugins_config_input())
            .await
            .unwrap_or_default();
        let mcp_config = config.to_mcp_config_with_loaded_plugins(&loaded_plugins);
        for conflict in mcp_config.mcp_server_catalog.conflicts() {
            tracing::warn!(
                server = conflict.name,
                outcome = ?conflict.outcome,
                contenders = ?conflict.contenders,
                "conflicting MCP server actions; using resolved catalog outcome"
            );
        }
        McpRuntimeProjection {
            plugins_available: !loaded_plugins.capability_summaries().is_empty(),
            config: mcp_config,
        }
    }
}
