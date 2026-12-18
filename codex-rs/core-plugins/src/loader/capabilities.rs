use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::app_mcp_routing::apps_route_available;
use crate::manifest::PluginManifest;
use crate::manifest::PluginManifestHooks;
use crate::manifest::PluginManifestMcpServers;
use crate::manifest::PluginManifestPaths;
use crate::manifest::load_plugin_manifest;
use codex_config::HooksFile;
use codex_config::types::McpServerConfig;
use codex_config::types::PluginMcpServerConfig;
use codex_connectors::parse_plugin_app_config;
use codex_connectors::parse_plugin_app_config_value;
use codex_core_skills::PluginSkillSnapshots;
use codex_core_skills::SkillMetadata;
use codex_core_skills::config_rules::SkillConfigRules;
use codex_core_skills::config_rules::resolve_disabled_skill_paths;
use codex_core_skills::loader::SkillRoot;
use codex_core_skills::loader::load_skills_from_roots;
use codex_exec_server::LOCAL_FS;
use codex_mcp::parse_plugin_mcp_config;
use codex_plugin::AppDeclaration;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::find_plugin_manifest_path;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::Product;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

const DEFAULT_SKILLS_DIR_NAME: &str = "skills";
const DEFAULT_HOOKS_CONFIG_FILE: &str = "hooks/hooks.json";
const DEFAULT_MCP_CONFIG_FILE: &str = ".mcp.json";
const DEFAULT_APP_CONFIG_FILE: &str = ".app.json";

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

pub(crate) struct PluginSkillInventory {
    skills: Vec<SkillMetadata>,
    had_errors: bool,
    pub(super) retryable_failure: bool,
}

impl PluginSkillInventory {
    pub(crate) fn has_enabled_skills(&self, skill_config_rules: &SkillConfigRules) -> bool {
        contains_enabled_skill(
            &self.skills,
            &resolve_disabled_skill_paths(&self.skills, skill_config_rules),
        )
    }

    pub(super) fn resolve(mut self, skill_config_rules: &SkillConfigRules) -> ResolvedPluginSkills {
        codex_core_skills::config_rules::apply_skill_metadata_overrides(
            &mut self.skills, skill_config_rules,
        );
        let disabled_skill_paths = resolve_disabled_skill_paths(&self.skills, skill_config_rules);
        ResolvedPluginSkills {
            skills: self.skills,
            disabled_skill_paths,
            had_errors: self.had_errors,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPluginSkills {
    pub skills: Vec<SkillMetadata>,
    pub disabled_skill_paths: HashSet<AbsolutePathBuf>,
    pub had_errors: bool,
}

impl ResolvedPluginSkills {
    pub fn has_enabled_skills(&self) -> bool {
        self.had_errors || contains_enabled_skill(&self.skills, &self.disabled_skill_paths)
    }
}

fn contains_enabled_skill(
    skills: &[SkillMetadata],
    disabled_skill_paths: &HashSet<AbsolutePathBuf>,
) -> bool {
    skills
        .iter()
        .any(|skill| !disabled_skill_paths.contains(&skill.path_to_skills_md))
}

pub async fn load_plugin_skills(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    manifest: &PluginManifest,
    restriction_product: Option<Product>,
    skill_config_rules: &SkillConfigRules,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
) -> ResolvedPluginSkills {
    load_plugin_skill_inventory(
        plugin_root,
        plugin_id,
        manifest,
        restriction_product,
        plugin_skill_snapshots,
    )
    .await
    .resolve(skill_config_rules)
}

pub(crate) async fn load_plugin_skill_inventory(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    manifest: &PluginManifest,
    restriction_product: Option<Product>,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
) -> PluginSkillInventory {
    let root_for_discovery = plugin_root.clone();
    let manifest_paths = manifest.paths.clone();
    let roots = match tokio::task::spawn_blocking(move || {
        plugin_skill_roots(&root_for_discovery, &manifest_paths)
    })
    .await
    {
        Ok(roots) => roots,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                "failed to discover plugin skill roots: {err}"
            );
            return PluginSkillInventory {
                skills: Vec::new(),
                had_errors: true,
                retryable_failure: true,
            };
        }
    };
    load_plugin_skill_inventory_from_roots(
        plugin_root,
        plugin_id,
        manifest,
        roots,
        restriction_product,
        plugin_skill_snapshots,
    )
    .await
}

pub(super) async fn load_plugin_skill_inventory_from_roots(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    manifest: &PluginManifest,
    roots: Vec<AbsolutePathBuf>,
    restriction_product: Option<Product>,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
) -> PluginSkillInventory {
    let roots = roots
        .into_iter()
        .map(|path| SkillRoot {
            path,
            scope: SkillScope::User,
            file_system: Arc::clone(&LOCAL_FS),
            plugin_id: Some(plugin_id.as_key()),
            plugin_namespace: Some(manifest.name.clone()),
            plugin_root: Some(plugin_root.clone()),
        })
        .collect::<Vec<_>>();
    let outcome = load_skills_from_roots(roots, plugin_skill_snapshots).await;
    let had_errors = !outcome.errors.is_empty();
    let retryable_failure = outcome.has_retryable_read_failures();
    let skills = outcome
        .skills
        .into_iter()
        .filter(|skill| skill.matches_product_restriction_for_product(restriction_product))
        .collect::<Vec<_>>();

    PluginSkillInventory { skills, had_errors, retryable_failure }
}

pub(super) fn plugin_skill_roots(
    plugin_root: &AbsolutePathBuf,
    manifest_paths: &PluginManifestPaths,
) -> Vec<AbsolutePathBuf> {
    let mut paths = if manifest_paths.skills.is_empty() {
        default_skill_roots(plugin_root)
    } else {
        manifest_paths.skills.clone()
    };
    paths.sort_unstable();
    paths.dedup();
    paths
}

fn default_skill_roots(plugin_root: &AbsolutePathBuf) -> Vec<AbsolutePathBuf> {
    let skills_dir = plugin_root.join(DEFAULT_SKILLS_DIR_NAME);
    if skills_dir.is_dir() {
        vec![skills_dir]
    } else {
        Vec::new()
    }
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

fn default_config_path(plugin_root: &Path, name: &str) -> std::io::Result<Vec<AbsolutePathBuf>> {
    let path = plugin_root.join(name);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            Ok(AbsolutePathBuf::try_from(path).ok().into_iter().collect())
        }
        Ok(_) => Ok(Vec::new()),
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

pub async fn load_plugin_apps(plugin_root: &Path) -> Vec<AppDeclaration> {
    let root = plugin_root.to_path_buf();
    let paths = tokio::task::spawn_blocking(move || match load_plugin_manifest(&root) {
        Some(manifest) => plugin_app_config_paths(&root, &manifest.paths),
        None => default_config_path(&root, DEFAULT_APP_CONFIG_FILE),
    })
    .await;
    match paths {
        Ok(Ok(paths)) => load_apps_from_paths(plugin_root, paths).await.apps,
        Ok(Err(err)) => {
            warn!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to inspect plugin app paths"
            );
            Vec::new()
        }
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to inspect plugin app manifest"
            );
            Vec::new()
        }
    }
}

pub(crate) async fn load_plugin_apps_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> Vec<AppDeclaration> {
    discover_plugin_apps_from_manifest(plugin_root, manifest_paths)
        .await
        .apps
}

pub(super) async fn discover_plugin_apps_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> PluginAppDiscovery {
    let root = plugin_root.to_path_buf();
    let manifest_paths = manifest_paths.clone();
    let paths = tokio::task::spawn_blocking(move || {
        plugin_app_config_paths(&root, &manifest_paths).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|result| result);
    let paths = match paths {
        Ok(paths) => paths,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to inspect plugin app paths"
            );
            return PluginAppDiscovery {
                warnings: vec!["failed to inspect plugin app config paths".to_string()],
                retryable_failure: true,
                ..Default::default()
            };
        }
    };
    load_apps_from_paths(plugin_root, paths).await
}

pub fn plugin_app_declarations_from_value(value: &JsonValue) -> Vec<AppDeclaration> {
    let Ok(mut apps) = parse_plugin_app_config_value(value.clone()) else {
        return Vec::new();
    };
    apps.retain(|app| !app.connector_id.0.trim().is_empty());
    let mut seen_connector_ids = HashSet::new();
    apps.retain(|app| seen_connector_ids.insert(app.connector_id.0.clone()));
    apps
}

fn plugin_app_config_paths(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> std::io::Result<Vec<AbsolutePathBuf>> {
    if let Some(path) = &manifest_paths.apps {
        return Ok(vec![path.clone()]);
    }
    default_config_path(plugin_root, DEFAULT_APP_CONFIG_FILE)
}

#[derive(Default)]
pub(super) struct PluginHookDiscovery {
    pub(super) sources: Vec<PluginHookSource>,
    pub(super) warnings: Vec<String>,
    pub(super) retryable_failure: bool,
}

// Discover plugin-bundled hooks from manifest `hooks` entries when present
// (path, paths, inline object, or inline objects), otherwise from the default
// `hooks/hooks.json` file.
pub fn load_plugin_hooks(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    manifest_paths: &PluginManifestPaths,
) -> (Vec<PluginHookSource>, Vec<String>) {
    let discovery = discover_plugin_hooks(plugin_root, plugin_id, plugin_data_root, manifest_paths);
    (discovery.sources, discovery.warnings)
}

pub(super) fn discover_plugin_hooks(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    manifest_paths: &PluginManifestPaths,
) -> PluginHookDiscovery {
    let mut discovery = PluginHookDiscovery::default();
    match &manifest_paths.hooks {
        Some(PluginManifestHooks::Paths(paths)) => {
            for path in paths {
                append_plugin_hook_file(plugin_root, plugin_id, plugin_data_root, path, &mut discovery);
            }
        }
        Some(PluginManifestHooks::Inline(hooks_files)) => {
            let manifest_path = find_plugin_manifest_path(plugin_root.as_path())
                .and_then(|path| AbsolutePathBuf::try_from(path).ok())
                .unwrap_or_else(|| plugin_root.join(".codex-plugin/plugin.json"));
            for (index, hooks_file) in hooks_files.iter().enumerate() {
                if hooks_file.hooks.is_empty() {
                    continue;
                }
                discovery.sources.push(PluginHookSource {
                    plugin_id: plugin_id.clone(),
                    plugin_root: plugin_root.clone(),
                    plugin_data_root: plugin_data_root.clone(),
                    source_path: manifest_path.clone(),
                    source_relative_path: format!("plugin.json#hooks[{index}]"),
                    hooks: hooks_file.hooks.clone(),
                });
            }
        }
        None => match default_config_path(plugin_root.as_path(), DEFAULT_HOOKS_CONFIG_FILE) {
            Ok(paths) => {
                for path in paths {
                    append_plugin_hook_file(plugin_root, plugin_id, plugin_data_root, &path, &mut discovery);
                }
            }
            Err(err) => {
                let path = plugin_root.join(DEFAULT_HOOKS_CONFIG_FILE);
                discovery.warnings.push(format!(
                    "failed to inspect plugin hooks config {}: {err}",
                    path.display()
                ));
                discovery.retryable_failure = true;
            }
        },
    }
    discovery
}

// Append one resolved plugin hook file, keeping source metadata for runtime
// reporting and collecting load warnings for startup surfacing.
fn append_plugin_hook_file(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    path: &AbsolutePathBuf,
    discovery: &mut PluginHookDiscovery,
) {
    let contents = match fs::read_to_string(path.as_path()) {
        Ok(contents) => contents,
        Err(err) => {
            discovery.warnings.push(format!(
                "failed to read plugin hooks config {}: {err}",
                path.display()
            ));
            discovery.retryable_failure = true;
            return;
        }
    };
    let parsed = match serde_json::from_str::<HooksFile>(&contents) {
        Ok(parsed) => parsed,
        Err(err) => {
            discovery.warnings.push(format!(
                "failed to parse plugin hooks config {}: {err}",
                path.display()
            ));
            return;
        }
    };
    if parsed.hooks.is_empty() {
        return;
    }

    let source_relative_path = path
        .as_path()
        .strip_prefix(plugin_root.as_path())
        .unwrap_or(path.as_path())
        .to_string_lossy()
        .replace('\\', "/");

    discovery.sources.push(PluginHookSource {
        plugin_id: plugin_id.clone(),
        plugin_root: plugin_root.clone(),
        plugin_data_root: plugin_data_root.clone(),
        source_path: path.clone(),
        source_relative_path,
        hooks: parsed.hooks,
    });
}

async fn load_apps_from_paths(
    plugin_root: &Path,
    app_config_paths: Vec<AbsolutePathBuf>,
) -> PluginAppDiscovery {
    let mut discovery = PluginAppDiscovery::default();
    for app_config_path in app_config_paths {
        let contents = match tokio::fs::read_to_string(app_config_path.as_path()).await {
            Ok(contents) => contents,
            Err(err) => {
                discovery.warnings.push(format!(
                    "failed to read plugin app config {} ({})",
                    app_config_path.display(),
                    err.kind()
                ));
                discovery.retryable_failure = true;
                continue;
            }
        };
        let declarations = match parse_plugin_app_config(&contents) {
            Ok(declarations) => declarations,
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::loader",
                    path = %app_config_path.display(),
                    "failed to parse plugin app config: {err}"
                );
                discovery.warnings.push(format!(
                    "failed to parse plugin app config {} at line {}, column {}",
                    app_config_path.display(),
                    err.line(),
                    err.column()
                ));
                continue;
            }
        };

        discovery.apps.extend(declarations.into_iter().filter(|app| {
            if app.connector_id.0.trim().is_empty() {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin = %plugin_root.display(),
                    "plugin app config is missing an app id"
                );
                discovery.warnings.push(format!(
                    "plugin app config {} is missing an app id",
                    app_config_path.display()
                ));
                false
            } else {
                true
            }
        }));
    }
    discovery
}

#[derive(Debug, Default)]
pub(super) struct PluginAppDiscovery {
    pub(super) apps: Vec<AppDeclaration>,
    pub(super) warnings: Vec<String>,
    pub(super) retryable_failure: bool,
}

pub async fn plugin_capability_summary_from_root(
    plugin_id: &PluginId,
    plugin_root: &AbsolutePathBuf,
) -> Option<PluginCapabilitySummary> {
    let root = plugin_root.clone();
    let (manifest, has_skills) = tokio::task::spawn_blocking(move || {
        let manifest = load_plugin_manifest(root.as_path())?;
        let has_skills = !plugin_skill_roots(&root, &manifest.paths).is_empty();
        Some((manifest, has_skills))
    })
    .await
    .unwrap_or_else(|err| {
        warn!(
            target: "codex_core_plugins::loader",
            error = %err, "failed to inspect plugin capabilities"
        );
        None
    })?;

    let (mcp_servers, app_declarations) = tokio::join!(
        load_plugin_mcp_servers_from_manifest(
            plugin_root.as_path(),
            &manifest.paths,
            /*plugin_policy*/ None,
        ),
        load_plugin_apps_from_manifest(plugin_root.as_path(), &manifest.paths),
    );
    let mut mcp_server_names = mcp_servers.into_keys().collect::<Vec<_>>();
    mcp_server_names.sort_unstable();
    mcp_server_names.dedup();

    let app_connector_ids = app_connector_ids_from_declarations(&app_declarations);

    Some(PluginCapabilitySummary {
        config_name: plugin_id.as_key(),
        display_name: plugin_id.plugin_name().to_string(),
        description: None,
        has_skills,
        mcp_server_names,
        app_connector_ids,
    })
}

pub async fn load_plugin_mcp_servers(
    plugin_root: &Path,
    auth_mode: Option<AuthMode>,
) -> HashMap<String, McpServerConfig> {
    let root = plugin_root.to_path_buf();
    let Some(manifest) = tokio::task::spawn_blocking(move || load_plugin_manifest(&root))
        .await
        .unwrap_or_else(|err| {
            warn!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to inspect plugin MCP manifest"
            );
            None
        })
    else {
        return HashMap::new();
    };

    let mut mcp_servers =
        load_plugin_mcp_servers_from_manifest(plugin_root, &manifest.paths, /*plugin_policy*/ None)
            .await;
    if !apps_route_available(auth_mode) || mcp_servers.is_empty() {
        return mcp_servers;
    }

    let mut app_declarations = load_plugin_apps_from_manifest(plugin_root, &manifest.paths).await;
    apply_app_mcp_routing_policy(
        &mut app_declarations,
        &mut mcp_servers,
        auth_mode,
        /*plugin_active*/ true,
    );
    mcp_servers
}

pub(crate) async fn load_plugin_mcp_servers_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
    plugin_policy: Option<&HashMap<String, PluginMcpServerConfig>>,
) -> HashMap<String, McpServerConfig> {
    discover_plugin_mcp_servers_from_manifest(plugin_root, manifest_paths, plugin_policy)
        .await
        .mcp_servers
}

pub(super) async fn discover_plugin_mcp_servers_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
    plugin_policy: Option<&HashMap<String, PluginMcpServerConfig>>,
) -> PluginMcpDiscovery {
    let mut discovery = PluginMcpDiscovery::default();
    let mcp_servers = &mut discovery.mcp_servers;
    match &manifest_paths.mcp_servers {
        Some(PluginManifestMcpServers::Object(object_servers)) => {
            let plugin_mcp = load_mcp_servers_from_manifest_object(plugin_root, object_servers);
            discovery.warnings.extend(plugin_mcp.warnings);
            for (name, mut config) in plugin_mcp.mcp_servers {
                if let Some(policy) = plugin_policy.and_then(|policy| policy.get(&name)) {
                    apply_plugin_mcp_server_policy(&mut config, policy);
                }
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
                let plugin_mcp = load_mcp_servers_from_file(plugin_root, &mcp_config_path).await;
                discovery.retryable_failure |= plugin_mcp.retryable_failure;
                discovery.warnings.extend(plugin_mcp.warnings);
                for (name, mut config) in plugin_mcp.mcp_servers {
                    if let Some(policy) = plugin_policy.and_then(|policy| policy.get(&name)) {
                        apply_plugin_mcp_server_policy(&mut config, policy);
                    }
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

    discovery
}

async fn load_mcp_servers_from_file(
    plugin_root: &Path,
    mcp_config_path: &AbsolutePathBuf,
) -> PluginMcpDiscovery {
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
    let parsed = match parse_plugin_mcp_config(plugin_root, &contents) {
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
            "invalid plugin MCP server {:?} in {}",
            error.name,
            mcp_config_path.display()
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
    plugin_root: &Path,
    object_config: &str,
) -> PluginMcpDiscovery {
    let parsed = match parse_plugin_mcp_config(plugin_root, object_config) {
        Ok(parsed) => parsed,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                plugin = %plugin_root.display(),
                "failed to parse plugin manifest MCP object: {err}"
            );
            return PluginMcpDiscovery {
                warnings: vec!["failed to parse plugin manifest MCP object".to_string()],
                ..Default::default()
            };
        }
    };
    let mut warnings = Vec::new();
    for error in parsed.errors {
        warnings.push(format!(
            "invalid plugin manifest MCP server {:?}",
            error.name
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
pub(super) struct PluginMcpDiscovery {
    pub(super) mcp_servers: HashMap<String, McpServerConfig>,
    pub(super) warnings: Vec<String>,
    pub(super) retryable_failure: bool,
}
