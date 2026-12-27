//! Owns choosing plugins to suggest from the cached remote catalog.

use std::collections::HashSet;
use std::sync::Arc;

use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_connectors::canonical_connector_id;
use codex_login::CodexAuth;

use crate::PluginsManager;
use super::ToolSuggestDiscoverablePlugin;
use super::ToolSuggestPluginDiscoveryInput;
use super::is_tool_suggest_fallback_plugin;

impl PluginsManager {
    pub(super) async fn remote_candidates(
        self: &Arc<Self>,
        input: &ToolSuggestPluginDiscoveryInput,
        auth: Option<&CodexAuth>,
        discoverable_plugins: &mut Vec<ToolSuggestDiscoverablePlugin>,
        remote_installed_marketplaces: Vec<crate::remote::RemoteMarketplace>,
    ) {
        let loaded = self.plugins_for_config(&input.plugins).await;
        let installed_app_connector_ids = loaded
            .capability_summaries()
            .iter()
            .flat_map(|plugin| plugin.app_connector_ids.iter())
            .map(|connector_id| connector_id.0.as_str())
            .chain(input.loaded_plugin_app_connector_ids.iter().map(String::as_str))
            .filter_map(canonical_connector_id)
            .collect::<HashSet<_>>();
        let installed_remote_plugin_ids = remote_installed_marketplaces
            .iter()
            .flat_map(|marketplace| marketplace.plugins.iter())
            .map(|plugin| plugin.remote_plugin_id.clone())
            .collect::<HashSet<_>>();
        for plugin in self
            .cached_global_remote_discoverable_plugins_for_config(&input.plugins, auth)
            .await
        {
            let is_configured_plugin = input
                .configured_plugin_ids
                .contains(plugin.config_id.as_str())
                || input
                    .configured_plugin_ids
                    .contains(plugin.remote_plugin_id.as_str());
            let is_fallback_plugin = is_tool_suggest_fallback_plugin(&plugin.config_id);
            let matches_installed_app = plugin
                .app_ids
                .iter()
                .filter_map(|app_id| canonical_connector_id(app_id))
                .any(|app_id| installed_app_connector_ids.contains(app_id));
            let is_disabled = input
                .disabled_plugin_ids
                .contains(plugin.config_id.as_str())
                || input
                    .disabled_plugin_ids
                    .contains(plugin.remote_plugin_id.as_str());
            if installed_remote_plugin_ids.contains(&plugin.remote_plugin_id)
                || plugin.install_policy == PluginInstallPolicy::NotAvailable
                || plugin.availability == PluginAvailability::DisabledByAdmin
                || is_disabled
                || (!is_configured_plugin && !is_fallback_plugin && !matches_installed_app)
            {
                continue;
            }

            discoverable_plugins.push(ToolSuggestDiscoverablePlugin {
                id: plugin.config_id,
                remote_plugin_id: Some(plugin.remote_plugin_id),
                name: plugin.name,
                description: plugin.description,
                mcp_server_names: Vec::new(),
                app_connector_ids: plugin.app_ids,
            });
        }
    }
}
