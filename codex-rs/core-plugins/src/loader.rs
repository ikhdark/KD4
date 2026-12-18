use crate::is_openai_curated_marketplace_name;
use crate::manifest::load_plugin_manifest;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginSeedEntry;
use crate::store::PluginStore;
use codex_config::ConfigLayerStack;
use codex_config::types::McpServerConfig;
use codex_config::types::PluginConfig;
use codex_core_skills::PluginSkillSnapshots;
use codex_core_skills::config_rules::SkillConfigRules;
use codex_core_skills::config_rules::skill_config_rules_from_stack;
use codex_plugin::LoadedPlugin;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use codex_protocol::protocol::Product;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

mod cache_refresh;
mod capabilities;
mod materialize;

pub use cache_refresh::configured_curated_plugin_ids_from_codex_home;
pub use cache_refresh::curated_plugin_cache_version;
pub use cache_refresh::refresh_curated_plugin_cache;
pub(crate) use cache_refresh::refresh_non_curated_plugin_cache_from_marketplaces;
pub(crate) use cache_refresh::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use capabilities::PluginHookDiscovery;
use capabilities::PluginMcpDiscovery;
pub(crate) use capabilities::PluginSkillInventory;
pub use capabilities::ResolvedPluginSkills;
use capabilities::discover_plugin_apps_from_manifest;
use capabilities::discover_plugin_hooks;
use capabilities::discover_plugin_mcp_servers_from_manifest;
pub use capabilities::load_plugin_apps;
pub(crate) use capabilities::load_plugin_apps_from_manifest;
pub use capabilities::load_plugin_hooks;
pub use capabilities::load_plugin_mcp_servers;
pub(crate) use capabilities::load_plugin_mcp_servers_from_manifest;
pub(crate) use capabilities::load_plugin_skill_inventory;
use capabilities::load_plugin_skill_inventory_from_roots;
pub use capabilities::load_plugin_skills;
pub use capabilities::plugin_app_declarations_from_value;
pub use capabilities::plugin_capability_summary_from_root;
use capabilities::plugin_skill_roots;
pub use materialize::MaterializedMarketplacePluginSource;
pub use materialize::materialize_marketplace_plugin_source;

/// Hook declarations and warnings resolved without loading other plugin capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginHookLoadOutcome {
    pub hook_sources: Vec<PluginHookSource>,
    pub hook_load_warnings: Vec<String>,
}

pub(crate) struct LoadedPlugins {
    pub(crate) plugins: Vec<LoadedPlugin<McpServerConfig>>,
    pub(crate) retryable_failure: bool,
}

enum PluginLoadScope {
    WithSkills {
        all_capabilities: bool,
        configured_remote_skills_only: bool,
        restriction_product: Option<Product>,
        skill_config_rules: SkillConfigRules,
        plugin_skill_snapshots: Option<PluginSkillSnapshots>,
    },
    HooksOnly,
}

#[derive(Debug)]
pub(crate) struct NonCuratedCacheRefreshOutcome {
    pub(crate) cache_refreshed: bool,
    pub(crate) errors: Vec<NonCuratedCacheRefreshError>,
}

#[derive(Debug)]
pub(crate) struct NonCuratedCacheRefreshError {
    pub(crate) marketplace_name: String,
    pub(crate) message: String,
}

pub(crate) fn plugin_load_warnings(plugins: &[LoadedPlugin<McpServerConfig>]) -> Vec<String> {
    let mut warnings = Vec::new();
    for plugin in plugins.iter().filter(|plugin| plugin.enabled) {
        warnings.extend(plugin.load_warnings.iter().map(|warning| {
            format!(
                "Plugin `{}`: {warning}. Other plugin capabilities were not disabled by this failure.",
                plugin.config_name
            )
        }));
        if let Some(error) = plugin.error.as_deref() {
            warn!(
                plugin = plugin.config_name,
                path = %plugin.root.display(),
                "failed to load plugin: {error}"
            );
            warnings.push(format!(
                "Failed to load plugin `{}`: {error}",
                plugin.config_name
            ));
        }
    }
    warnings
}

/// Load configured plugins without applying auth-dependent runtime policies.
#[instrument(level = "trace", skip_all)]
pub(crate) async fn load_plugins_from_layer_stack(
    config_layer_stack: &ConfigLayerStack,
    extra_plugins: HashMap<String, PluginConfig>,
    store: &PluginStore,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
    restriction_product: Option<Product>,
    remote_global_catalog_active: bool,
    configured_remote_skills_only: bool,
) -> Result<LoadedPlugins, String> {
    load_plugins_from_layer_stack_with_scope(
        config_layer_stack,
        extra_plugins,
        store,
        remote_global_catalog_active,
        PluginLoadScope::WithSkills {
            all_capabilities: true,
            configured_remote_skills_only,
            restriction_product,
            skill_config_rules: skill_config_rules_from_stack(config_layer_stack),
            plugin_skill_snapshots: plugin_skill_snapshots.cloned(),
        },
    )
    .await
}

/// Apply the same skill and required-app rules without reading hooks or MCP.
pub(crate) async fn load_plugin_skill_roots_from_layer_stack(
    config_layer_stack: &ConfigLayerStack,
    extra_plugins: HashMap<String, PluginConfig>,
    store: &PluginStore,
    plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
    restriction_product: Option<Product>,
    remote_global_catalog_active: bool,
    configured_remote_skills_only: bool,
) -> Result<LoadedPlugins, String> {
    load_plugins_from_layer_stack_with_scope(
        config_layer_stack,
        extra_plugins,
        store,
        remote_global_catalog_active,
        PluginLoadScope::WithSkills {
            all_capabilities: false,
            configured_remote_skills_only,
            restriction_product,
            skill_config_rules: skill_config_rules_from_stack(config_layer_stack),
            plugin_skill_snapshots: plugin_skill_snapshots.cloned(),
        },
    )
    .await
}

/// A plugin's skills drive the app it declares `required`. When config
/// disables that app its tools are never exposed, so listing the skills would
/// only offer a dead end.
fn withhold_skills_without_required_apps(
    config_layer_stack: &ConfigLayerStack,
    plugins: &mut [LoadedPlugin<McpServerConfig>],
) {
    // An invalid apps policy is reported where apps are resolved; do not guess here.
    let Ok(policy) = codex_connectors::AppToolPolicyEvaluator::new(config_layer_stack) else {
        return;
    };
    for plugin in plugins {
        if plugin
            .apps
            .iter()
            .any(|app| app.required && !policy.app_enabled(&app.connector_id.0))
        {
            plugin.skill_roots.clear();
            plugin.has_enabled_skills = false;
        }
    }
}

async fn load_plugins_from_layer_stack_with_scope(
    config_layer_stack: &ConfigLayerStack,
    extra_plugins: HashMap<String, PluginConfig>,
    store: &PluginStore,
    remote_global_catalog_active: bool,
    scope: PluginLoadScope,
) -> Result<LoadedPlugins, String> {
    let stack_for_config = config_layer_stack.clone();
    let store_for_config = store.clone();
    let configured_only = matches!(&scope, PluginLoadScope::WithSkills {
        configured_remote_skills_only: true, ..
    });
    let (configured_plugins, marketplace_sources, implicit_skills) = tokio::task::spawn_blocking(move || {
        let marketplace_config = stack_for_config.effective_config();
        let configured = configured_plugins_from_stack(&stack_for_config, store_for_config.codex_home().as_path());
        // Preserve MCP, apps and hooks; filter only auto-added remote skill
        // roots, before inventory parsing and before cache publication.
        let mut implicit_skills = HashSet::new();
        if configured_only {
            for key in extra_plugins.keys() {
                if let Ok(id) = PluginId::parse(key)
                    && id.marketplace_name() == REMOTE_GLOBAL_MARKETPLACE_NAME
                    && !configured.contains_key(key)
                    && !configured.contains_key(&format!("{}@{}", id.plugin_name(), crate::OPENAI_CURATED_MARKETPLACE_NAME))
                {
                    implicit_skills.insert(key.clone());
                }
            }
        }
        let configured_plugins = merge_configured_plugins_with_remote_installed(
            configured,
            extra_plugins,
            &store_for_config,
            remote_global_catalog_active,
        );
        let mut configured_plugins: Vec<_> = configured_plugins.into_iter().collect();
        configured_plugins.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

        let configured_plugin_ids = configured_plugins
            .iter()
            .filter_map(|(configured_name, _)| PluginId::parse(configured_name).ok())
            .collect::<Vec<_>>();
        let mut marketplace_sources = HashMap::new();
        for id in &configured_plugin_ids {
            let marketplace_name = id.marketplace_name();
            if is_openai_curated_marketplace_name(marketplace_name) {
                continue;
            }
            if let Some(marketplace) = marketplace_config.get("marketplaces").and_then(|value| value.get(marketplace_name)) {
                marketplace_sources.entry(marketplace_name.to_owned()).or_insert_with(|| {
                    crate::installed_marketplaces::configured_marketplace_source_identity(marketplace_name, marketplace)
                });
            }
        }
        (configured_plugins, marketplace_sources, implicit_skills)
    })
    .await
    .map_err(|err| format!("failed to resolve configured plugins: {err}"))?;

    const MAX_CONCURRENT_PLUGIN_LOADS: usize = 4;
    let scope = Arc::new(scope);
    let plugin_count = configured_plugins.len();
    let mut configured = configured_plugins.into_iter().enumerate();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut completed = Vec::with_capacity(plugin_count);
    let mut retryable_failure = false;
    loop {
        while in_flight.len() < MAX_CONCURRENT_PLUGIN_LOADS {
            let Some((index, (configured_name, plugin))) = configured.next() else {
                break;
            };
            let expected_source = PluginId::parse(&configured_name)
                .ok()
                .and_then(|id| marketplace_sources.get(id.marketplace_name()).cloned());
            let store = store.clone();
            let scope = Arc::clone(&scope);
            let skip_skills = implicit_skills.contains(&configured_name);
            in_flight.spawn(async move {
                let (plugin, retryable_failure) =
                    load_plugin(configured_name, &plugin, &store, &scope, expected_source, skip_skills).await;
                (index, plugin, retryable_failure)
            });
        }
        let Some(result) = in_flight.join_next().await else {
            break;
        };
        let (index, plugin, retry) =
            result.map_err(|err| format!("failed to load configured plugin: {err}"))?;
        completed.push((index, plugin));
        retryable_failure |= retry;
    }
    // Consumers keep the first active plugin for duplicates. Do not expose completion order.
    completed.sort_unstable_by_key(|(index, _)| *index);
    let mut plugins = completed
        .into_iter()
        .map(|(_, plugin)| plugin)
        .collect::<Vec<_>>();
    if matches!(&*scope, PluginLoadScope::WithSkills { .. }) {
        withhold_skills_without_required_apps(config_layer_stack, &mut plugins);
    }
    Ok(LoadedPlugins {
        plugins,
        retryable_failure,
    })
}

/// Load hooks from enabled plugins without loading their skills, MCP servers, or apps.
pub async fn load_plugin_hooks_from_layer_stack(
    config_layer_stack: &ConfigLayerStack,
    extra_plugins: HashMap<String, PluginConfig>,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> PluginHookLoadOutcome {
    let plugins = load_plugins_from_layer_stack_with_scope(
        config_layer_stack,
        extra_plugins,
        store,
        remote_global_catalog_active,
        PluginLoadScope::HooksOnly,
    )
    .await;
    let plugins = match plugins {
        Ok(loaded) => loaded.plugins,
        Err(warning) => {
            return PluginHookLoadOutcome {
                hook_sources: Vec::new(),
                hook_load_warnings: vec![warning],
            };
        }
    };
    let mut hook_load_warnings = plugin_load_warnings(&plugins);
    hook_load_warnings.extend(
        plugins
            .iter()
            .filter(|plugin| plugin.is_active())
            .flat_map(|plugin| plugin.hook_load_warnings.iter().cloned()),
    );
    PluginHookLoadOutcome {
        hook_sources: plugins
            .iter()
            .filter(|plugin| plugin.is_active())
            .flat_map(|plugin| plugin.hook_sources.iter().cloned())
            .collect(),
        hook_load_warnings,
    }
}

fn merge_configured_plugins_with_remote_installed(
    mut configured_plugins: HashMap<String, PluginConfig>,
    extra_plugins: HashMap<String, PluginConfig>,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> HashMap<String, PluginConfig> {
    if remote_global_catalog_active {
        configured_plugins.retain(|plugin_key, _| match PluginId::parse(plugin_key) {
            Ok(plugin_id) => plugin_id.marketplace_name() != crate::OPENAI_CURATED_MARKETPLACE_NAME,
            Err(_) => true,
        });
        configured_plugins.extend(extra_plugins);
        return configured_plugins;
    }

    let mut local_curated_installed_plugin_keys = HashMap::<String, Vec<String>>::new();
    for plugin_key in configured_plugins.keys() {
        let Ok(plugin_id) = PluginId::parse(plugin_key) else {
            continue;
        };
        if !is_openai_curated_marketplace_name(plugin_id.marketplace_name())
            || store.active_plugin_version(&plugin_id).is_none()
        {
            continue;
        }
        local_curated_installed_plugin_keys
            .entry(plugin_id.plugin_name().to_string())
            .or_default()
            .push(plugin_key.clone());
    }

    for (plugin_key, plugin_config) in extra_plugins {
        let remote_curated_plugin_name = installed_plugin_name_for_marketplace(
            &plugin_key,
            REMOTE_GLOBAL_MARKETPLACE_NAME,
            store,
        );
        let local_curated_plugin_keys = remote_curated_plugin_name
            .as_ref()
            .and_then(|plugin_name| local_curated_installed_plugin_keys.get(plugin_name));

        if local_curated_plugin_keys.is_some() {
            continue;
        }

        configured_plugins.insert(plugin_key, plugin_config);
    }

    configured_plugins
}

fn installed_plugin_name_for_marketplace(
    plugin_key: &str,
    marketplace_name: &str,
    store: &PluginStore,
) -> Option<String> {
    let plugin_id = PluginId::parse(plugin_key).ok()?;
    if plugin_id.marketplace_name() != marketplace_name {
        return None;
    }
    store.active_plugin_root(&plugin_id)?;
    Some(plugin_id.plugin_name().to_string())
}

pub fn remote_installed_plugins_to_config(
    plugins: &[RemoteInstalledPlugin],
    store: &PluginStore,
) -> HashMap<String, PluginConfig> {
    remote_installed_entries_to_config(
        plugins.iter().map(|plugin| {
            (
                plugin.name.as_str(),
                plugin.marketplace_name.as_str(),
                plugin.id.as_str(),
                plugin.enabled,
            )
        }),
        store,
    )
}

/// Projects a persisted remote installed seed exactly as an observed set.
pub(crate) fn remote_installed_plugin_seed_to_config(
    plugins: &[RemoteInstalledPluginSeedEntry],
    store: &PluginStore,
) -> HashMap<String, PluginConfig> {
    remote_installed_entries_to_config(
        plugins.iter().map(|plugin| {
            (
                plugin.name.as_str(),
                plugin.marketplace_name.as_str(),
                plugin.id.as_str(),
                plugin.enabled,
            )
        }),
        store,
    )
}

fn remote_installed_entries_to_config<'a>(
    plugins: impl Iterator<Item = (&'a str, &'a str, &'a str, bool)>,
    store: &PluginStore,
) -> HashMap<String, PluginConfig> {
    plugins
        .filter_map(|(name, marketplace_name, remote_id, enabled)| {
            let plugin_id = match PluginId::new(name.to_string(), marketplace_name.to_string()) {
                Ok(plugin_id) => plugin_id,
                Err(err) => {
                    warn!(
                        plugin = %name,
                        remote_id = %remote_id,
                        error = %err,
                        "ignoring invalid remote installed plugin name"
                    );
                    return None;
                }
            };
            // The same local name/marketplace can refer to different remote
            // bundles. Only project a committed exact identity, including seeds.
            if store.committed_remote_plugin_id(&plugin_id).ok().flatten().as_deref() != Some(remote_id) {
                return None;
            }
            Some((
                plugin_id.as_key(),
                PluginConfig {
                    enabled,
                    mcp_servers: HashMap::new(),
                },
            ))
        })
        .collect()
}

async fn load_plugin(
    config_name: String,
    plugin: &PluginConfig,
    store: &PluginStore,
    scope: &PluginLoadScope,
    expected_source: Option<Result<String, String>>,
    skip_skills: bool,
) -> (LoadedPlugin<McpServerConfig>, bool) {
    let plugin_id = PluginId::parse(&config_name);
    let installation_retryable = plugin_id.is_ok();
    let installation = if let Ok(plugin_id) = &plugin_id {
        let plugin_id = plugin_id.clone();
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.read_plugin(&plugin_id)).await
            .map_err(|err| format!("failed to resolve plugin root: {err}"))
            .and_then(|result| result.map_err(|err| err.to_string()))
    } else {
        Err("invalid plugin id".to_string())
    };
    let root = installation
        .as_ref()
        .ok()
        .and_then(|installation| installation.root.clone())
        .unwrap_or_else(|| match &plugin_id {
            Ok(plugin_id) => store.plugin_base_root(plugin_id),
            Err(_) => store.root().clone(),
        });
    let mut loaded_plugin = LoadedPlugin {
        config_name,
        manifest_name: None,
        plugin_namespace: None,
        manifest_description: None,
        tool_exposure: None,
        root,
        installation_id: installation.as_ref().ok().and_then(|installation| installation.installation_id.clone()),
        enabled: plugin.enabled,
        skill_roots: Vec::new(),
        disabled_skill_paths: HashSet::new(),
        has_enabled_skills: false,
        mcp_servers: HashMap::new(),
        apps: Vec::new(),
        hook_sources: Vec::new(),
        hook_load_warnings: Vec::new(),
        load_warnings: Vec::new(),
        error: None,
    };

    if !plugin.enabled {
        return (loaded_plugin, false);
    }

    // Keep this shared lease through manifest, MCP, hook and skill parsing.
    // Publishers fail busy rather than replacing files midway through a read.
    let installation = match installation {
        Ok(installation) => installation,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return (loaded_plugin, installation_retryable);
        }
    };
    if let Some(expected_source) = expected_source {
        match expected_source {
            Ok(expected) if installation.matches_marketplace_source(&expected) => {}
            Ok(_) => {
                loaded_plugin.error = Some("installed plugin belongs to a different or unverified marketplace source; reinstall it from the configured marketplace".to_string());
                return (loaded_plugin, false);
            }
            Err(err) => {
                loaded_plugin.error = Some(err);
                return (loaded_plugin, false);
            }
        }
    }
    let active_plugin_root = installation.root.clone();
    let (loaded_plugin_id, plugin_root) = match plugin_id {
        Ok(plugin_id) => {
            let Some(plugin_root) = active_plugin_root else {
                loaded_plugin.error = Some("plugin is not installed".to_string());
                return (loaded_plugin, false);
            };
            (plugin_id, plugin_root)
        }
        Err(err) => {
            loaded_plugin.error = Some(err.to_string());
            return (loaded_plugin, false);
        }
    };

    if let PluginLoadScope::WithSkills {
        plugin_skill_snapshots: Some(snapshots),
        ..
    } = scope
    {
        let store = store.clone();
        let id = loaded_plugin_id.clone();
        let root = plugin_root.clone();
        let installation_id = installation.installation_id.clone();
        snapshots.bind_installation(plugin_root.clone(), loaded_plugin_id.as_key(), Arc::new(move || {
            store.read_plugin(&id).ok().filter(|current|
                current.root.as_ref() == Some(&root) && current.installation_id == installation_id)
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>)
        }));
    }

    let root_for_manifest = plugin_root.clone();
    let load_skill_roots = !skip_skills && matches!(scope, PluginLoadScope::WithSkills { .. });
    let manifest = tokio::task::spawn_blocking(move || {
        if !root_for_manifest.as_path().is_dir() {
            return Err("path does not exist or is not a directory".to_string());
        }
        let manifest = load_plugin_manifest(root_for_manifest.as_path())
            .ok_or_else(|| "missing or invalid plugin.json".to_string())?;
        let skill_roots = if load_skill_roots {
            plugin_skill_roots(&root_for_manifest, &manifest.paths)
        } else {
            Vec::new()
        };
        Ok((manifest, skill_roots))
    })
    .await
    .unwrap_or_else(|err| Err(format!("failed to read plugin manifest: {err}")));
    let (manifest, skill_roots) = match manifest {
        Ok(manifest) => manifest,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return (loaded_plugin, true);
        }
    };

    let manifest_paths = &manifest.paths;
    loaded_plugin.plugin_namespace = Some(manifest.name.clone());
    let read_full = matches!(
        scope,
        PluginLoadScope::WithSkills {
            all_capabilities: true,
            ..
        }
    );
    let read_hooks = read_full || matches!(scope, PluginLoadScope::HooksOnly);
    let hooks = async {
        if !read_hooks {
            return Ok(PluginHookDiscovery::default());
        }
        let plugin_root = plugin_root.clone();
        let plugin_id = loaded_plugin_id.clone();
        let plugin_data_root = store.plugin_data_root(&plugin_id);
        let manifest_paths = manifest_paths.clone();
        tokio::task::spawn_blocking(move || {
            discover_plugin_hooks(&plugin_root, &plugin_id, &plugin_data_root, &manifest_paths)
        })
        .await
    };
    let mut retryable_failure = false;
    let hooks = match scope {
        PluginLoadScope::WithSkills {
            restriction_product,
            skill_config_rules,
            plugin_skill_snapshots,
            ..
        } => {
            loaded_plugin.manifest_name = Some(manifest.display_name().to_string());
            loaded_plugin.manifest_description = manifest.description.clone();
            loaded_plugin.skill_roots = skill_roots;
            let mcp = async {
                if !read_full {
                    return PluginMcpDiscovery::default();
                }
                discover_plugin_mcp_servers_from_manifest(
                    plugin_root.as_path(),
                    manifest_paths,
                    Some(&plugin.mcp_servers),
                )
                .await
            };
            let (inventory, mcp_servers, apps, hooks) = tokio::join!(
                load_plugin_skill_inventory_from_roots(
                    &plugin_root,
                    &loaded_plugin_id,
                    &manifest,
                    loaded_plugin.skill_roots.clone(),
                    *restriction_product,
                    plugin_skill_snapshots.as_ref(),
                ),
                mcp,
                discover_plugin_apps_from_manifest(plugin_root.as_path(), manifest_paths),
                hooks,
            );
            retryable_failure |= inventory.retryable_failure;
            let resolved_skills = inventory.resolve(skill_config_rules);
            loaded_plugin.has_enabled_skills = resolved_skills.has_enabled_skills();
            loaded_plugin.disabled_skill_paths = resolved_skills.disabled_skill_paths;
            loaded_plugin.mcp_servers = mcp_servers.mcp_servers;
            loaded_plugin.apps = apps.apps;
            retryable_failure |= mcp_servers.retryable_failure || apps.retryable_failure;
            loaded_plugin.load_warnings.extend(mcp_servers.warnings);
            loaded_plugin.load_warnings.extend(apps.warnings);
            loaded_plugin.tool_exposure = manifest.tool_exposure.clone();
            hooks
        }
        PluginLoadScope::HooksOnly => hooks.await,
    };
    match hooks {
        Ok(hooks) => {
            loaded_plugin.hook_sources = hooks.sources;
            loaded_plugin.hook_load_warnings = hooks.warnings;
            retryable_failure |= hooks.retryable_failure;
        }
        Err(err) => {
            loaded_plugin.error = Some(format!("failed to read plugin hooks: {err}"));
            retryable_failure = true;
        }
    }
    (loaded_plugin, retryable_failure)
}
