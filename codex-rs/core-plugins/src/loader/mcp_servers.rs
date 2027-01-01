//! Owns discovering the MCP servers a plugin bundles, with the user's policy applied.

use std::collections::HashMap;
use std::path::Path;

use codex_config::types::McpServerConfig;
use codex_config::types::PluginMcpServerConfig;
use codex_mcp::PluginFolders;
use codex_mcp::parse_plugin_mcp_config;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;

use crate::loader::capabilities::default_config_path;
use crate::manifest::PluginManifestMcpServers;
use crate::manifest::PluginManifestPaths;

const MANIFEST_MCP_OBJECT_INVALID: &str = "failed to parse plugin manifest MCP object";

/// Where a plugin keeps its MCP servers when its manifest names no path.
pub const DEFAULT_MCP_CONFIG_FILE: &str = ".mcp.json";

fn apply_plugin_mcp_server_policy(config: &mut McpServerConfig, policy: &PluginMcpServerConfig) {
    config.enabled = policy.enabled;
    if let Some(approval_mode) = policy.default_tools_approval_mode {
        config.default_tools_approval_mode = Some(approval_mode);
    }
    if let Some(enabled_tools) = &policy.enabled_tools {
        config.enabled_tools = Some(enabled_tools.clone());
    }
    if let Some(disabled_tools) = &policy.disabled_tools {
        config.disabled_tools = Some(disabled_tools.clone());
    }
    for (tool_name, tool_policy) in &policy.tools {
        let tool_config = config.tools.entry(tool_name.clone()).or_default();
        if let Some(approval_mode) = tool_policy.approval_mode {
            tool_config.approval_mode = Some(approval_mode);
        }
    }
}

/// Applies the user's settings for the servers of one plugin. Settings whose name
/// differs only by case or by `-` and `_` still restrict the server they can only
/// mean. They never grant an approval there, and the warning gives the exact name.
fn apply_plugin_mcp_policies(
    servers: &mut HashMap<String, McpServerConfig>,
    policies: &HashMap<String, PluginMcpServerConfig>,
) -> Vec<String> {
    let mut unmatched = Vec::new();
    for (name, policy) in policies {
        match servers.get_mut(name) {
            Some(config) => apply_plugin_mcp_server_policy(config, policy),
            None => unmatched.push((name, policy)),
        }
    }
    unmatched.sort_unstable_by_key(|(name, _)| *name);
    let similar_form = |name: &str| name.to_ascii_lowercase().replace('_', "-");
    let mut warnings = Vec::new();
    for (name, policy) in unmatched {
        let mut similar = servers
            .iter_mut()
            .filter(|(server, _)| {
                !policies.contains_key(server.as_str()) && similar_form(server) == similar_form(name)
            });
        if let (Some((server, config)), None) = (similar.next(), similar.next()) {
            let enabled = config.enabled && policy.enabled;
            let restrictions = PluginMcpServerConfig {
                default_tools_approval_mode: None,
                tools: HashMap::new(),
                ..policy.clone()
            };
            apply_plugin_mcp_server_policy(config, &restrictions);
            config.enabled = enabled;
            if policy.default_tools_approval_mode.is_some() || !policy.tools.is_empty() {
                warnings.push(format!(
                    "the approval settings for MCP server `{name}` are not applied, because the server is named `{server}`"
                ));
            }
            continue;
        }
        let mut known = servers.keys().map(|server| format!("`{server}`")).collect::<Vec<_>>();
        known.sort_unstable();
        warnings.push(format!(
            "the settings for MCP server `{name}` have no effect; the plugin provides {}",
            known.join(", ")
        ));
    }
    warnings
}

fn plugin_mcp_config_paths(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> std::io::Result<Vec<AbsolutePathBuf>> {
    if let Some(PluginManifestMcpServers::Path(path)) = &manifest_paths.mcp_servers {
        return Ok(vec![path.clone()]);
    }
    default_config_path(plugin_root, DEFAULT_MCP_CONFIG_FILE)
}

pub(crate) async fn discover_plugin_mcp_servers_from_manifest(
    folders: PluginFolders<'_>,
    manifest_paths: &PluginManifestPaths,
    plugin_policy: Option<&HashMap<String, PluginMcpServerConfig>>,
) -> PluginMcpDiscovery {
    let plugin_root = folders.root;
    let mut discovery = PluginMcpDiscovery {
        warnings: manifest_paths.warnings.mcp_servers.clone(),
        ..Default::default()
    };
    let mcp_servers = &mut discovery.mcp_servers;
    match &manifest_paths.mcp_servers {
        Some(PluginManifestMcpServers::Object(object_servers)) => {
            let plugin_mcp = load_mcp_servers_from_manifest_object(folders, object_servers);
            discovery.warnings.extend(plugin_mcp.warnings);
            for (name, config) in plugin_mcp.mcp_servers {
                if mcp_servers.insert(name.clone(), config).is_some() {
                    warn!(
                        target: "codex_core_plugins::loader",
                        plugin = %plugin_root.display(),
                        server = name,
                        "plugin manifest MCP object overwrote an earlier server definition"
                    );
                }
            }
        }
        Some(PluginManifestMcpServers::Path(_)) | None => {
            let root = plugin_root.to_path_buf();
            let manifest_paths = manifest_paths.clone();
            let paths = tokio::task::spawn_blocking(move || {
                plugin_mcp_config_paths(&root, &manifest_paths).map_err(|err| err.to_string())
            })
            .await
            .map_err(|err| err.to_string())
            .and_then(|result| result)
            .unwrap_or_else(|err| {
                discovery.retryable_failure = true;
                warn!(
                    target: "codex_core_plugins::loader",
                    error = %err, "failed to inspect plugin MCP paths"
                );
                discovery
                    .warnings
                    .push("failed to inspect plugin MCP config paths".to_string());
                Vec::new()
            });
            for mcp_config_path in paths {
                let plugin_mcp = load_mcp_servers_from_file(folders, &mcp_config_path).await;
                discovery.retryable_failure |= plugin_mcp.retryable_failure;
                discovery.warnings.extend(plugin_mcp.warnings);
                for (name, config) in plugin_mcp.mcp_servers {
                    if mcp_servers.insert(name.clone(), config).is_some() {
                        warn!(
                            target: "codex_core_plugins::loader",
                            plugin = %plugin_root.display(),
                            path = %mcp_config_path.display(),
                            server = name,
                            "plugin MCP file overwrote an earlier server definition"
                        );
                    }
                }
            }
        }
    }

    // Without any server the other warnings already say what is wrong.
    if let Some(policies) = plugin_policy
        && !discovery.mcp_servers.is_empty()
    {
        let warnings = apply_plugin_mcp_policies(&mut discovery.mcp_servers, policies);
        discovery.warnings.extend(warnings);
    }
    discovery
}

async fn load_mcp_servers_from_file(
    folders: PluginFolders<'_>,
    mcp_config_path: &AbsolutePathBuf,
) -> PluginMcpDiscovery {
    let plugin_root = folders.root;
    let contents = match tokio::fs::read_to_string(mcp_config_path.as_path()).await {
        Ok(contents) => contents,
        Err(err) => {
            return PluginMcpDiscovery {
                warnings: vec![format!(
                    "failed to read plugin MCP config {} ({})",
                    mcp_config_path.display(),
                    err.kind()
                )],
                retryable_failure: true,
                ..Default::default()
            };
        }
    };
    let parsed = match parse_plugin_mcp_config(folders, &contents) {
        Ok(parsed) => parsed,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                path = %mcp_config_path.display(),
                "failed to parse plugin MCP config: {err}"
            );
            return PluginMcpDiscovery {
                warnings: vec![format!(
                    "failed to parse plugin MCP config {} at line {}, column {}",
                    mcp_config_path.display(),
                    err.line(),
                    err.column()
                )],
                ..Default::default()
            };
        }
    };
    let mut warnings = Vec::new();
    for error in parsed.errors {
        warnings.push(format!(
            "invalid plugin MCP server {:?} in {}: {}",
            error.name,
            mcp_config_path.display(),
            error.message
        ));
        warn!(
            target: "codex_core_plugins::loader",
            plugin = %plugin_root.display(),
            server = error.name,
            path = %mcp_config_path.display(),
            error = error.message,
            "failed to parse plugin MCP server"
        );
    }
    PluginMcpDiscovery {
        mcp_servers: parsed.servers.into_iter().collect(),
        warnings,
        ..Default::default()
    }
}

fn load_mcp_servers_from_manifest_object(
    folders: PluginFolders<'_>,
    object_config: &str,
) -> PluginMcpDiscovery {
    let plugin_root = folders.root;
    let parsed = match parse_plugin_mcp_config(folders, object_config) {
        Ok(parsed) => parsed,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                plugin = %plugin_root.display(),
                "{MANIFEST_MCP_OBJECT_INVALID}: {err}"
            );
            return PluginMcpDiscovery {
                warnings: vec![MANIFEST_MCP_OBJECT_INVALID.to_string()],
                ..Default::default()
            };
        }
    };
    let mut warnings = Vec::new();
    for error in parsed.errors {
        warnings.push(format!(
            "invalid plugin manifest MCP server {:?}: {}",
            error.name, error.message
        ));
        warn!(
            target: "codex_core_plugins::loader",
            plugin = %plugin_root.display(),
            server = error.name,
            error = error.message,
            "failed to parse plugin manifest MCP object server"
        );
    }
    PluginMcpDiscovery {
        mcp_servers: parsed.servers.into_iter().collect(),
        warnings,
        ..Default::default()
    }
}

#[derive(Debug, Default)]
pub(crate) struct PluginMcpDiscovery {
    pub(crate) mcp_servers: HashMap<String, McpServerConfig>,
    pub(crate) warnings: Vec<String>,
    pub(in crate::loader) retryable_failure: bool,
}
