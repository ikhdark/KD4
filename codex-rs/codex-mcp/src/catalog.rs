//! Owns which declaration supplies each named MCP server.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::HashMap;

use codex_config::McpServerConfig;

/// Plugin identity retained with an MCP registration for tool attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpPluginAttribution {
    plugin_id: String,
    display_name: String,
}

impl McpPluginAttribution {
    pub fn new(plugin_id: String, display_name: String) -> Self {
        Self {
            plugin_id,
            display_name,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }
}

/// The component that declared an MCP server registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerSource {
    Plugin(McpPluginAttribution),
    Config,
}

impl McpServerSource {
    pub fn plugin_attribution(&self) -> Option<&McpPluginAttribution> {
        match self {
            Self::Plugin(plugin) => Some(plugin),
            Self::Config => None,
        }
    }
}

/// The user's configuration wins over plugins, and an earlier plugin over a later one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RegistrationPrecedence {
    Plugin(Reverse<usize>),
    Config,
}

/// One named MCP server declaration before source resolution.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerRegistration {
    name: String,
    server: ResolvedMcpServer,
    precedence: RegistrationPrecedence,
}

impl McpServerRegistration {
    pub fn from_config(name: String, config: McpServerConfig) -> Self {
        Self {
            name,
            server: ResolvedMcpServer {
                source: McpServerSource::Config,
                config,
            },
            precedence: RegistrationPrecedence::Config,
        }
    }

    pub fn from_plugin(
        name: String,
        attribution: McpPluginAttribution,
        plugin_order: usize,
        config: McpServerConfig,
    ) -> Self {
        Self {
            name,
            server: ResolvedMcpServer {
                source: McpServerSource::Plugin(attribution),
                config,
            },
            precedence: RegistrationPrecedence::Plugin(Reverse(plugin_order)),
        }
    }
}

/// A server name that several plugins declare, and the source that supplies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConflict {
    pub name: String,
    pub outcome: McpServerSource,
    pub contenders: Vec<McpPluginAttribution>,
}

/// Mutable inputs used to produce an immutable resolved catalog.
#[derive(Clone, Debug, Default)]
pub struct McpCatalogBuilder {
    registrations: Vec<McpServerRegistration>,
}

impl McpCatalogBuilder {
    pub fn register(&mut self, registration: McpServerRegistration) {
        self.registrations.push(registration);
    }

    pub fn build(mut self) -> ResolvedMcpCatalog {
        self.registrations
            .sort_by_key(|registration| registration.precedence);

        let mut servers = BTreeMap::<String, ResolvedMcpServer>::new();
        let mut plugins_by_name = BTreeMap::<String, Vec<McpPluginAttribution>>::new();
        for registration in self.registrations {
            if let Some(plugin) = registration.server.source.plugin_attribution() {
                plugins_by_name
                    .entry(registration.name.clone())
                    .or_default()
                    .push(plugin.clone());
            }
            servers.insert(registration.name, registration.server);
        }

        let conflicts = plugins_by_name
            .into_iter()
            .filter(|(_, contenders)| contenders.len() > 1)
            .filter_map(|(name, contenders)| {
                let outcome = servers.get(&name)?.source.clone();
                Some(McpServerConflict {
                    name,
                    outcome,
                    contenders,
                })
            })
            .collect();

        ResolvedMcpCatalog { servers, conflicts }
    }
}

/// A single winning MCP registration.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedMcpServer {
    source: McpServerSource,
    config: McpServerConfig,
}

impl ResolvedMcpServer {
    pub fn source(&self) -> &McpServerSource {
        &self.source
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }
}

/// Immutable result of MCP registration resolution.
#[derive(Clone, Debug, Default)]
pub struct ResolvedMcpCatalog {
    servers: BTreeMap<String, ResolvedMcpServer>,
    conflicts: Vec<McpServerConflict>,
}

impl ResolvedMcpCatalog {
    pub fn builder() -> McpCatalogBuilder {
        McpCatalogBuilder::default()
    }

    pub fn server(&self, name: &str) -> Option<&ResolvedMcpServer> {
        self.servers.get(name)
    }

    pub fn enabled_configs(&self) -> impl Iterator<Item = &McpServerConfig> {
        self.servers.values().map(ResolvedMcpServer::config).filter(|config| config.enabled)
    }

    pub fn configured_servers(&self) -> HashMap<String, McpServerConfig> {
        self.servers
            .iter()
            .map(|(name, server)| (name.clone(), server.config.clone()))
            .collect()
    }

    /// Returns whether both catalogs resolve to the same winning servers and sources.
    pub fn has_same_servers(&self, other: &Self) -> bool {
        self.servers == other.servers
    }

    /// Returns package attribution for each winning plugin-owned server.
    pub fn plugin_attributions_by_server_name(&self) -> HashMap<String, McpPluginAttribution> {
        self.plugin_attributions()
            .map(|(name, attribution)| (name.to_owned(), attribution.clone()))
            .collect()
    }

    pub(crate) fn plugin_attributions(&self) -> impl Iterator<Item = (&str, &McpPluginAttribution)> {
        self.servers.iter().filter_map(|(name, server)| {
            Some((name.as_str(), server.source().plugin_attribution()?))
        })
    }

    pub fn conflicts(&self) -> &[McpServerConflict] {
        &self.conflicts
    }
}

