use std::collections::HashMap;
use std::sync::Arc;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::AppDeclaration;
use crate::PluginCapabilitySummary;
use crate::PluginHookSource;
use crate::app_connector_ids_from_declarations;
use crate::prompt_safe_plugin_description;

/// A plugin that was loaded from disk, including merged MCP server definitions.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedPlugin<M> {
    pub config_name: String,
    pub manifest_name: Option<String>,
    pub plugin_namespace: Option<String>,
    pub manifest_description: Option<String>,
    pub root: AbsolutePathBuf,
    /// Exact committed publication observed while parsing this capability snapshot.
    pub installation_id: Option<String>,
    pub enabled: bool,
    pub mcp_servers: HashMap<String, M>,
    pub apps: Vec<AppDeclaration>,
    pub hook_sources: Vec<PluginHookSource>,
    pub hook_load_warnings: Vec<String>,
    pub load_warnings: Vec<String>,
    pub error: Option<String>,
}

impl<M> LoadedPlugin<M> {
    pub fn is_active(&self) -> bool {
        self.enabled && self.error.is_none()
    }

    pub fn display_name(&self) -> &str {
        self.manifest_name.as_deref().unwrap_or(&self.config_name)
    }
}

fn active_plugins<M>(plugins: &[LoadedPlugin<M>]) -> impl Iterator<Item = &LoadedPlugin<M>> {
    plugins.iter().filter(|plugin| plugin.is_active())
}

fn plugin_capability_summary_from_active<M>(
    plugin: &LoadedPlugin<M>,
) -> Option<PluginCapabilitySummary> {
    let mut mcp_server_names: Vec<String> = plugin.mcp_servers.keys().cloned().collect();
    mcp_server_names.sort_unstable();

    let summary = PluginCapabilitySummary {
        config_name: plugin.config_name.clone(),
        display_name: plugin.display_name().to_string(),
        description: prompt_safe_plugin_description(plugin.manifest_description.as_deref()),
        mcp_server_names,
        app_connector_ids: app_connector_ids_from_declarations(&plugin.apps),
    };

        (!summary.mcp_server_names.is_empty()
        || !summary.app_connector_ids.is_empty())
    .then_some(summary)
}

/// Runtime view of loaded plugins and their derived capability summaries.
///
/// Callers must apply any runtime capability policies before constructing this outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginLoadOutcome<M> {
    plugins: Arc<[LoadedPlugin<M>]>,
    capability_summaries: Arc<[PluginCapabilitySummary]>,
    load_warnings: Arc<[String]>,
    discovery_warnings_start: usize,
}

impl<M> Default for PluginLoadOutcome<M> {
    fn default() -> Self {
        Self::from_plugins(Vec::new())
    }
}

impl<M> PluginLoadOutcome<M> {
    pub fn from_plugins(plugins: Vec<LoadedPlugin<M>>) -> Self {
        let capability_summaries = active_plugins(&plugins)
            .filter_map(plugin_capability_summary_from_active)
            .collect::<Vec<_>>()
            .into();
        Self {
            plugins: plugins.into(),
            capability_summaries,
            load_warnings: Arc::default(),
            discovery_warnings_start: 0,
        }
    }

    pub fn with_load_warnings(self, warnings: Vec<String>) -> Self {
        self.with_load_diagnostics(warnings, Vec::new())
    }

    pub fn with_load_diagnostics(
        mut self,
        mut capability_warnings: Vec<String>,
        discovery_warnings: Vec<String>,
    ) -> Self {
        self.discovery_warnings_start = capability_warnings.len();
        capability_warnings.extend(discovery_warnings);
        self.load_warnings = capability_warnings.into();
        self
    }

    pub fn load_warnings(&self) -> &[String] {
        &self.load_warnings
    }

    /// Warnings that some enabled plugin packages could not be examined.
    /// These apply to inventories of any component, including hook listing.
    pub fn discovery_warnings(&self) -> &[String] {
        &self.load_warnings[self.discovery_warnings_start..]
    }

    pub fn effective_plugin_hook_sources(&self) -> Vec<PluginHookSource> {
        active_plugins(&self.plugins)
            .flat_map(|plugin| plugin.hook_sources.iter().cloned())
            .collect()
    }

    pub fn effective_plugin_hook_warnings(&self) -> Vec<String> {
        active_plugins(&self.plugins)
            .flat_map(|plugin| plugin.hook_load_warnings.iter().cloned())
            .collect()
    }

    pub fn capability_summaries(&self) -> &[PluginCapabilitySummary] {
        &self.capability_summaries
    }

    pub fn plugins(&self) -> &[LoadedPlugin<M>] {
        &self.plugins
    }
}
