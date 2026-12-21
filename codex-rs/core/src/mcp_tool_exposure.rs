use std::collections::BTreeSet;

use codex_analytics::SkillInvocation;
use codex_mcp::ResolvedMcpCatalog;
use codex_mcp::ToolInfo as McpToolInfo;
use codex_mcp::tool_is_model_visible;
use tracing::instrument;

use crate::tools::exposure::DirectMcpToolEntrypoint;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DirectMcpToolSelection {
    exact_tools: BTreeSet<DirectMcpToolEntrypoint>,
}

impl DirectMcpToolSelection {
    fn includes(&self, tool: &McpToolInfo) -> bool {
        self.exact_tools.contains(&DirectMcpToolEntrypoint {
            server_name: tool.server_name.clone(),
            tool_name: tool.tool.name.to_string(),
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SelectedSkillMcpExposure {
    pub(crate) selection: DirectMcpToolSelection,
    pub(crate) direct_entrypoints: Vec<DirectMcpToolEntrypoint>,
    pub(crate) diagnostics: Vec<String>,
}

pub(crate) fn resolve_selected_skill_mcp_exposure(
    selected_skills: &[SkillInvocation],
    loaded_plugins: &codex_core_plugins::PluginLoadOutcome,
    all_mcp_tools: &[McpToolInfo],
    catalog: &ResolvedMcpCatalog,
) -> SelectedSkillMcpExposure {
    let mut result = SelectedSkillMcpExposure::default();
    let selected_plugin_skills = selected_skills
        .iter()
        .filter_map(|invocation| {
            invocation
                .plugin_id
                .as_deref()
                .map(|plugin_id| (plugin_id, invocation.skill_name.as_str()))
        })
        .collect::<BTreeSet<_>>();
    for (plugin_id, skill_name) in selected_plugin_skills {
        let Some(plugin) = loaded_plugins
            .plugins()
            .iter()
            .find(|plugin| plugin.is_active() && plugin.config_name == plugin_id)
        else {
            continue;
        };

        let declaration = match plugin.tool_exposure.as_ref() {
            None => {
                // Undeclared tools remain available through deferred discovery.
                continue;
            }
            Some(codex_plugin::manifest::PluginToolExposure::Invalid(message)) => {
                result.diagnostics.push(format!(
                    "plugin `{plugin_id}` has invalid explicit toolExposure metadata: {message}; promoting nothing"
                ));
                continue;
            }
            Some(codex_plugin::manifest::PluginToolExposure::Valid(config)) => {
                let Some(declaration) = config.skills.get(skill_name) else {
                    continue;
                };
                declaration
            }
        };

        let declared_tools = declaration
            .mcp_tools
            .iter()
            .flat_map(|(server_name, tool_names)| {
                tool_names
                    .iter()
                    .map(move |tool_name| DirectMcpToolEntrypoint {
                        server_name: server_name.clone(),
                        tool_name: tool_name.clone(),
                    })
            })
            .collect::<BTreeSet<_>>();
        for entrypoint in declared_tools {
            // A same-name override remains discoverable, but the declaring
            // plugin cannot promote a different owner's tools.
            if plugin.mcp_servers.contains_key(&entrypoint.server_name)
                && catalog.server(&entrypoint.server_name)
                    .and_then(|server| server.source().plugin_attribution())
                    .is_some_and(|owner| owner.plugin_id() == plugin_id)
                && all_mcp_tools.iter().any(|tool| {
                    tool.server_name == entrypoint.server_name
                        && tool.tool.name.as_ref() == entrypoint.tool_name
                        && tool_is_model_visible(tool)
                })
            {
                result.selection.exact_tools.insert(entrypoint);
            } else {
                result.diagnostics.push(format!(
                    "plugin `{plugin_id}` skill `{skill_name}` declares unavailable MCP entrypoint `{}/{}`",
                    entrypoint.server_name, entrypoint.tool_name
                ));
            }
        }
    }

    // The exact selection is already sorted, deduplicated and checked for visibility.
    result.direct_entrypoints = result.selection.exact_tools.iter().cloned().collect();
    result
}

pub(crate) struct McpToolExposure {
    pub(crate) direct_tools: Vec<McpToolInfo>,
    pub(crate) deferred_tools: Option<Vec<McpToolInfo>>,
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn build_mcp_tool_exposure(
    all_mcp_tools: &[McpToolInfo],
    search_tool_enabled: bool,
    direct_mcp_tools: &DirectMcpToolSelection,
) -> McpToolExposure {
    let deferred_tools: Vec<_> = all_mcp_tools
        .iter()
        .filter(|tool| tool_is_model_visible(tool))
        .cloned()
        .collect();

    if !search_tool_enabled {
        return McpToolExposure {
            direct_tools: deferred_tools,
            deferred_tools: None,
        };
    }

    let (direct_tools, deferred_tools) = deferred_tools
        .into_iter()
        .partition(|tool| direct_mcp_tools.includes(tool));

    McpToolExposure {
        direct_tools,
        deferred_tools: (!deferred_tools.is_empty()).then_some(deferred_tools),
    }
}
