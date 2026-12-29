//! Owns which plugin supplied an MCP server.

use std::collections::HashMap;

use codex_config::McpServerConfig;

use super::McpConfig;

#[derive(Debug, Clone, Default)]
pub struct ToolPluginProvenance {
    plugin_display_names_by_mcp_server_name: HashMap<String, Vec<String>>,
    plugin_ids_by_mcp_server_name: HashMap<String, String>,
    workspace_access: Option<tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>>,
}

impl ToolPluginProvenance {
    pub fn with_workspace_access(mut self, access: tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>) -> Self {
        self.workspace_access = Some(access);
        self
    }

    pub(crate) fn workspace_revision(&self) -> u64 {
        self.workspace_access.as_ref().map_or(0, |access| access.borrow().revision)
    }

    pub(crate) fn admits(&self, server: &str) -> bool {
        self.workspace_access.as_ref().is_none_or(|access| access.borrow().enabled)
            || !self.plugin_ids_by_mcp_server_name.contains_key(server)
    }

    pub fn plugin_display_names_for_mcp_server_name(&self, server_name: &str) -> &[String] {
        self.plugin_display_names_by_mcp_server_name
            .get(server_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_id_for_mcp_server_name(&self, server_name: &str) -> Option<&str> {
        self.plugin_ids_by_mcp_server_name
            .get(server_name)
            .map(String::as_str)
    }

    fn from_config(config: &McpConfig) -> Self {
        Self::for_servers(config, None)
    }

    pub(crate) fn for_servers(config: &McpConfig, servers: Option<&HashMap<String, McpServerConfig>>) -> Self {
        let includes = |name: &str| servers.is_none_or(|servers| servers.contains_key(name));
        let mut tool_plugin_provenance = Self::default();
        for (server_name, attribution) in config
            .mcp_server_catalog
            .plugin_attributions()
            .filter(|(name, _)| includes(name))
        {
            tool_plugin_provenance
                .plugin_display_names_by_mcp_server_name
                .insert(
                    server_name.to_owned(),
                    vec![attribution.display_name().to_string()],
                );
            tool_plugin_provenance
                .plugin_ids_by_mcp_server_name
                .insert(server_name.to_owned(), attribution.plugin_id().to_string());
        }
        tool_plugin_provenance
    }
}

pub fn tool_plugin_provenance(config: &McpConfig) -> ToolPluginProvenance {
    ToolPluginProvenance::from_config(config)
}
