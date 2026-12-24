//! Managed MCP server requirements and runtime catalog projection.

use std::collections::BTreeMap;
use std::collections::HashMap;

use codex_config::Constrained;
use codex_config::ConstraintResult;
use codex_config::McpServerRequirement;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_config::types::McpServerConfig;
use codex_config::types::McpServerDisabledReason;
use codex_core_plugins::PluginLoadOutcome;
use codex_features::Feature;
use codex_mcp::McpConfig;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerRegistration;
use codex_mcp::ResolvedMcpCatalog;
use rmcp::model::ElicitationCapability;
use rmcp::model::FormElicitationCapability;
use rmcp::model::UrlElicitationCapability;

use super::Config;

impl Config {
    /// Applies managed MCP requirements to servers supplied by one plugin.
    pub fn apply_plugin_mcp_server_requirements(
        &self,
        plugin_id: &str,
        mcp_servers: &mut HashMap<String, McpServerConfig>,
    ) {
        for (name, server) in mcp_servers {
            self.apply_plugin_mcp_requirement(plugin_id, name, server);
        }
    }

    fn apply_plugin_mcp_requirement(
        &self,
        plugin_id: &str,
        name: &str,
        server: &mut McpServerConfig,
    ) {
        let requirements = self.config_layer_stack.requirements();
        if let Some(plugins) = &requirements.plugins {
            let requirement = plugins
                .value
                .get(plugin_id)
                .and_then(|plugin| plugin.mcp_servers.as_ref())
                .and_then(|servers| servers.get(name));
            apply_mcp_requirement(server, requirement, &plugins.source);
        }
        // Only an explicitly empty global allowlist also bans plugin servers.
        if let Some(global) = &requirements.mcp_servers
            && global.value.is_empty()
        {
            apply_mcp_requirement(server, None, &global.source);
        }
    }

    pub async fn to_mcp_config(
        &self,
        plugins_manager: &codex_core_plugins::PluginsManager,
    ) -> McpConfig {
        self.to_mcp_config_with_plugin_registrations(
            plugins_manager,
            std::iter::empty::<McpServerRegistration>(),
        )
        .await
    }

    pub async fn to_mcp_config_with_plugin_registrations(
        &self,
        plugins_manager: &codex_core_plugins::PluginsManager,
        additional_plugin_registrations: impl IntoIterator<Item = McpServerRegistration>,
    ) -> McpConfig {
        let plugins_input = self.plugins_config_input();
        match plugins_manager.plugins_for_mcp(&plugins_input).await {
            Some(loaded) => self.to_mcp_config_with_loaded_plugins(&loaded, additional_plugin_registrations),
            None => self.to_mcp_config_with_loaded_plugins(&PluginLoadOutcome::default(), std::iter::empty()),
        }
    }

    pub fn to_mcp_config_with_loaded_plugins(
        &self,
        loaded_plugins: &PluginLoadOutcome,
        additional_plugin_registrations: impl IntoIterator<Item = McpServerRegistration>,
    ) -> McpConfig {
        let mut catalog = ResolvedMcpCatalog::builder();
        for (plugin_order, plugin) in loaded_plugins
            .plugins()
            .iter()
            .filter(|plugin| plugin.is_active())
            .enumerate()
        {
            let mut plugin_mcp_servers = plugin.mcp_servers.clone();
            self.apply_plugin_mcp_server_requirements(&plugin.config_name, &mut plugin_mcp_servers);
            let attribution = McpPluginAttribution::new(
                plugin.config_name.clone(),
                plugin.display_name().to_string(),
            );
            for (name, plugin_server) in plugin_mcp_servers {
                catalog.register(McpServerRegistration::from_plugin(
                    name,
                    attribution.clone(),
                    plugin_order,
                    plugin_server,
                ));
            }
        }
        for mut registration in additional_plugin_registrations {
            registration.edit_plugin_config(|plugin, name, server| {
                self.apply_plugin_mcp_requirement(plugin, name, server);
            });
            catalog.register(registration);
        }
        for (name, server) in self.mcp_servers.get() {
            catalog.register(McpServerRegistration::from_config(
                name.clone(),
                server.clone(),
            ));
        }

        McpConfig {
            approval_policy: self.permissions.approval_policy.clone(),
            prefix_mcp_tool_names: true,
            client_elicitation_capability: if self.features.enabled(Feature::AuthElicitation) {
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new())
            } else {
                // https://modelcontextprotocol.io/specification/2025-06-18/client/elicitation#capabilities
                // indicates this should be an empty object.
                ElicitationCapability::default()
            },
            mcp_server_catalog: catalog.build(),
        }
    }
}

fn apply_mcp_requirement(
    server: &mut McpServerConfig,
    requirement: Option<&McpServerRequirement>,
    source: &RequirementSource,
) {
    if requirement.is_some_and(|requirement| requirement.matches(server)) {
        server.disabled_reason = None;
    } else {
        server.enabled = false;
        server.disabled_reason = Some(McpServerDisabledReason::Requirements {
            source: source.clone(),
        });
    }
}

pub(super) fn constrain_mcp_servers(
    mcp_servers: HashMap<String, McpServerConfig>,
    mcp_requirements: Option<&Sourced<BTreeMap<String, McpServerRequirement>>>,
) -> ConstraintResult<Constrained<HashMap<String, McpServerConfig>>> {
    let Some(allowlist) = mcp_requirements.cloned() else {
        return Ok(Constrained::allow_any(mcp_servers));
    };

    Constrained::normalized(mcp_servers, move |mut servers| {
        for (name, server) in &mut servers {
            apply_mcp_requirement(server, allowlist.value.get(name), &allowlist.source);
        }
        servers
    })
}
