use std::sync::Arc;

use crate::config::Config;
use codex_core_plugins::PluginsManager;
use codex_mcp::McpConfig;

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
