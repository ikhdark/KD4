//! Runtime MCP layer refresh, managed server requirements and catalog projection.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;

use codex_config::Constrained;
use codex_config::ConstraintResult;
use codex_config::LoaderOverrides;
use codex_config::McpServerRequirement;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_config::config_toml::ConfigToml;
use codex_config::loader::load_config_layers_state;
use codex_config::types::McpServerConfig;
use codex_config::types::McpServerDisabledReason;
use codex_core_plugins::PluginLoadOutcome;
use codex_exec_server::LOCAL_FS;
use codex_features::Feature;
use codex_mcp::McpConfig;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerRegistration;
use codex_mcp::ResolvedMcpCatalog;
use codex_utils_absolute_path::AbsolutePathBuf;
use rmcp::model::ElicitationCapability;
use rmcp::model::FormElicitationCapability;
use rmcp::model::UrlElicitationCapability;
use toml::Value as TomlValue;

use super::Config;

impl Config {
    /// Re-read the user MCP layer while retaining the admitted system,
    /// project, profile and CLI layers and their existing precedence.
    pub async fn reload_user_mcp_configuration(&self) -> std::io::Result<Self> {
        let path = self.codex_home.join(codex_config::CONFIG_TOML_FILE);
        let stack = &self.config_layer_stack;
        if stack.get_layers(codex_config::ConfigLayerStackOrdering::LowestPrecedenceFirst, true)
            .iter().any(|layer| matches!(&layer.name, codex_config::ConfigLayerSource::User { file, .. }
                if file == &path && layer.is_disabled()))
        {
            return Ok(self.clone());
        }
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(raw) => raw.parse::<toml::Value>()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                toml::Value::Table(Default::default())
            }
            Err(error) => return Err(error),
        };
        let raw = codex_config::loader::resolve_relative_paths_in_config_toml(
            raw,
            self.codex_home.as_path(),
        )?;
        let layers = stack.with_user_config(&path, raw);
        let effective: ConfigToml = layers.deserialize_effective_config()?;
        let mut config = self.clone();
        config.mcp_servers.set(effective.mcp_servers)
            .map_err(std::io::Error::other)?;
        config.config_layer_stack = layers.into();
        Ok(config)
    }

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
        let loaded_plugins = plugins_manager.plugins_for_config(&plugins_input).await;
        self.to_mcp_config_with_loaded_plugins(&loaded_plugins, additional_plugin_registrations)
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

pub async fn load_global_mcp_servers(
    codex_home: &Path,
) -> std::io::Result<BTreeMap<String, McpServerConfig>> {
    // In general, Config::load_with_cli_overrides() should be used to load the
    // full config with requirements.toml applied, but in this case, we need
    // access to the raw TOML in order to warn the user about deprecated fields.
    //
    // Note that a more precise way to do this would be to audit the individual
    // config layers for deprecated fields rather than reporting on the merged
    // result.
    let cli_overrides = Vec::<(String, TomlValue)>::new();
    // There is no cwd/project context for this query, so this will not include
    // MCP servers defined in in-repo .codex/ folders.
    let cwd: Option<AbsolutePathBuf> = None;
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home,
        cwd,
        &cli_overrides,
        LoaderOverrides::default(),
        &codex_config::NoopThreadConfigLoader,
    )
    .await?;
    let merged_toml = config_layer_stack.effective_config();
    let Some(servers_value) = merged_toml.get("mcp_servers") else {
        return Ok(BTreeMap::new());
    };

    servers_value
        .clone()
        .try_into()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}
