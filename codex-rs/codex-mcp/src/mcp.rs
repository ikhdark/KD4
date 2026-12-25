//! MCP launch configuration and server selection.

mod permission_prompts;
pub(crate) mod plugin_provenance;
mod status_snapshot;

use std::collections::HashMap;

use codex_config::Constrained;
use codex_config::McpServerConfig;
use codex_protocol::protocol::AskForApproval;
use rmcp::model::ElicitationCapability;

use crate::ResolvedMcpCatalog;
pub use permission_prompts::McpPermissionPromptAutoApproveContext;
pub use permission_prompts::mcp_permission_prompt_is_auto_approved;
pub use plugin_provenance::ToolPluginProvenance;
pub use plugin_provenance::tool_plugin_provenance;
pub use status_snapshot::McpServerStatusSnapshot;
pub use status_snapshot::McpSnapshotDetail;
pub use status_snapshot::collect_mcp_server_status_snapshot_for_servers_with_detail;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Long-lived settings for MCP process launch, approvals and discovery.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Approval policy used for MCP tool calls and MCP elicitation requests.
    pub approval_policy: Constrained<AskForApproval>,
    /// Whether model-visible MCP tool namespaces should keep the legacy
    /// `mcp__` prefix.
    pub prefix_mcp_tool_names: bool,
    /// Client-side elicitation capabilities advertised during MCP initialization.
    pub client_elicitation_capability: ElicitationCapability,
    /// Resolved MCP registrations keyed by logical server name.
    pub mcp_server_catalog: ResolvedMcpCatalog,
}

pub fn configured_mcp_servers(config: &McpConfig) -> HashMap<String, McpServerConfig> {
    config.mcp_server_catalog.configured_servers()
}

pub(crate) fn selected_mcp_servers<'a>(
    config: &McpConfig,
    names: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, McpServerConfig> {
    names.into_iter().filter_map(|name| {
        config.mcp_server_catalog.server(name)
            .map(|server| (name.to_owned(), server.config().clone()))
    }).collect()
}
