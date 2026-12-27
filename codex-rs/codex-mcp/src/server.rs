use std::collections::HashMap;

use codex_config::AppToolApproval;
use codex_config::McpServerConfig;
/// Semantic metadata that must survive after the server is launched.
#[derive(Debug, Clone)]
pub(crate) struct McpServerMetadata {
    pub supports_parallel_tool_calls: bool,
    pub omit_tools_from: Vec<codex_config::McpToolSurface>,
    pub default_tools_approval_mode: Option<AppToolApproval>,
    pub tool_approval_modes: HashMap<String, AppToolApproval>,
}

impl McpServerMetadata {
    pub fn tool_approval_mode(&self, tool_name: &str) -> AppToolApproval {
        self.tool_approval_modes
            .get(tool_name)
            .copied()
            .or(self.default_tools_approval_mode)
            .unwrap_or_default()
    }
}

impl From<&McpServerConfig> for McpServerMetadata {
    fn from(config: &McpServerConfig) -> Self {
        Self {
            supports_parallel_tool_calls: config.supports_parallel_tool_calls,
            omit_tools_from: config.omit_tools_from.clone(),
            default_tools_approval_mode: config.default_tools_approval_mode,
            tool_approval_modes: config
                .tools
                .iter()
                .filter_map(|(name, config)| {
                    config
                        .approval_mode
                        .map(|approval_mode| (name.clone(), approval_mode))
                })
                .collect(),
        }
    }
}
