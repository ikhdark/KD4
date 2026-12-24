use std::sync::Arc;

use crate::config::Config;
use codex_config::McpServerConfig;
use codex_core_plugins::PluginsManager;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_mcp::McpConfig;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerRegistration;

/// Keep host reloads typed until the session projects its own contributors and
/// selected roots.
#[derive(Clone)]
pub(crate) enum PendingMcpRefresh {
    Reload { refresh_id: String, config: Arc<Config> },
    Reproject { refresh_id: Option<String>, configured_count: usize },
    Capability,
}

impl From<(Option<String>, Config)> for PendingMcpRefresh {
    fn from((refresh_id, config): (Option<String>, Config)) -> Self {
        match refresh_id {
            Some(refresh_id) => Self::Reload { refresh_id, config: Arc::new(config) },
            // Lifecycle refreshes already published the typed config and hooks.
            None => Self::reproject(&config, None),
        }
    }
}

impl PendingMcpRefresh {
    pub(crate) fn reproject(config: &Config, refresh_id: Option<String>) -> Self {
        Self::Reproject { refresh_id, configured_count: config.mcp_servers.get().len() }
    }

    pub(crate) fn refresh_id(&self) -> Option<String> {
        match self {
            Self::Reload { refresh_id, .. } => Some(refresh_id.clone()),
            Self::Reproject { refresh_id, .. } => refresh_id.clone(),
            Self::Capability => None,
        }
    }

    pub(crate) fn configured_server_count(&self) -> usize {
        match self {
            Self::Reload { config, .. } => config.mcp_servers.get().len(),
            Self::Reproject { configured_count, .. } => *configured_count,
            Self::Capability => 0,
        }
    }
}

/// MCP configuration and capability availability derived from the same inputs.
pub(crate) struct McpRuntimeProjection {
    pub(crate) config: McpConfig,
    pub(crate) plugins_available: bool,
}

enum OrderedMcpOverlay {
    Set {
        contributor_id: &'static str,
        contribution_order: usize,
        name: String,
        config: Box<McpServerConfig>,
    },
    Remove {
        contributor_id: &'static str,
        contribution_order: usize,
        name: String,
    },
}

#[derive(Clone)]
pub struct McpManager {
    plugins_manager: Arc<PluginsManager>,
    extensions: Arc<ExtensionRegistry<Config>>,
}

impl McpManager {
    pub fn new(plugins_manager: Arc<PluginsManager>) -> Self {
        Self::new_with_extensions(
            plugins_manager,
            codex_extension_api::empty_extension_registry(),
        )
    }

    /// Creates a manager that resolves host-installed MCP contributions.
    pub fn new_with_extensions(
        plugins_manager: Arc<PluginsManager>,
        extensions: Arc<ExtensionRegistry<Config>>,
    ) -> Self {
        Self {
            plugins_manager,
            extensions,
        }
    }

    /// Returns the MCP config after applying runtime-only extension overlays.
    pub async fn runtime_config(&self, config: &Config) -> McpConfig {
        self.runtime_config_with_context(McpServerContributionContext::global(config))
            .await
            .config
    }

    pub(crate) async fn runtime_config_for_step(
        &self,
        config: &Config,
        thread_init: &ExtensionDataInit,
        thread_store: &ExtensionData,
        originator: &str,
    ) -> McpRuntimeProjection {
        self.runtime_config_with_context(
            McpServerContributionContext::for_step(
                config,
                thread_init,
                thread_store,
                originator,
            ),
        )
        .await
    }

    pub(crate) async fn runtime_config_for_bound_step(
        &self,
        config: &Config,
        thread_init: &ExtensionDataInit,
        thread_store: &ExtensionData,
        originator: &str,
        roots: &[codex_exec_server::ResolvedSelectedCapabilityRoot],
    ) -> McpRuntimeProjection {
        self.runtime_config_with_context(
            McpServerContributionContext::for_step(
                config,
                thread_init,
                thread_store,
                originator,
            )
            .with_bound_roots(roots),
        )
        .await
    }

    async fn runtime_config_with_context(
        &self,
        context: McpServerContributionContext<'_, Config>,
    ) -> McpRuntimeProjection {
        let config = context.config();
        let mut selected_plugin_available = false;
        let mut selected_plugin_registrations = Vec::new();
        let mut overlays = Vec::new();
        // A contributor can emit multiple ordered actions, so order each action globally rather
        // than enumerating contributors.
        let mut contribution_order = 0;
        for contributor in self.extensions.mcp_server_contributors() {
            for contribution in contributor.contribute(context).await {
                match contribution {
                    McpServerContribution::Set { name, config } => {
                        overlays.push(OrderedMcpOverlay::Set {
                            contributor_id: contributor.id(),
                            contribution_order,
                            name,
                            config,
                        });
                    }
                    McpServerContribution::SelectedPlugin {
                        name,
                        plugin_id,
                        plugin_display_name,
                        selection_order,
                        config,
                    } => selected_plugin_registrations.push(
                        McpServerRegistration::from_selected_plugin(
                            name,
                            McpPluginAttribution::new(plugin_id, plugin_display_name),
                            selection_order,
                            *config,
                        ),
                    ),
                    McpServerContribution::SelectedPluginPackage { .. } => {
                        selected_plugin_available = true;
                    }
                    McpServerContribution::Remove { name } => {
                        overlays.push(OrderedMcpOverlay::Remove {
                            contributor_id: contributor.id(),
                            contribution_order,
                            name,
                        });
                    }
                }
                contribution_order += 1;
            }
        }

        let loaded_plugins = self
            .plugins_manager
            .plugins_for_mcp(&config.plugins_config_input())
            .await;
        if loaded_plugins.is_none() {
            selected_plugin_registrations.clear();
            selected_plugin_available = false;
        }
        let loaded_plugins = loaded_plugins.unwrap_or_default();
        let plugins_available =
            selected_plugin_available || !loaded_plugins.capability_summaries().is_empty();
        let mut mcp_config = config
            .to_mcp_config_with_loaded_plugins(&loaded_plugins, selected_plugin_registrations);
        let mut catalog = mcp_config.mcp_server_catalog.to_builder();
        for overlay in overlays {
            match overlay {
                OrderedMcpOverlay::Set {
                    contributor_id,
                    contribution_order,
                    name,
                    config,
                } => catalog.register(McpServerRegistration::from_extension(
                    name,
                    contributor_id,
                    contribution_order,
                    *config,
                )),
                OrderedMcpOverlay::Remove {
                    contributor_id,
                    contribution_order,
                    name,
                } => catalog.remove_extension(name, contributor_id, contribution_order),
            }
        }
        let catalog = catalog.build();
        for conflict in catalog.conflicts() {
            tracing::warn!(
                server = conflict.name,
                outcome = ?conflict.outcome,
                contenders = ?conflict.contenders,
                "conflicting MCP server actions; using resolved catalog outcome"
            );
        }
        mcp_config.mcp_server_catalog = catalog;
        McpRuntimeProjection {
            config: mcp_config,
            plugins_available,
        }
    }
}
