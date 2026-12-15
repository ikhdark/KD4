use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::app_mcp_routing::apps_route_available;
use crate::is_openai_curated_marketplace_name;
use crate::manifest::PluginManifest;
use crate::manifest::PluginManifestHooks;
use crate::manifest::PluginManifestMcpServers;
use crate::manifest::PluginManifestPaths;
use crate::manifest::load_plugin_manifest;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::list_marketplaces_with_home;
use crate::marketplace::load_marketplace_with_declared_names;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::npm_source::materialize_npm_plugin_source;
use crate::npm_source::npm_remote_plugin_integrity;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginSeedEntry;
use crate::store::PluginStore;
use crate::store::plugin_version_for_source;
use crate::store::plugin_version_for_source_with_fallback_manifest;
use codex_config::ConfigLayerStack;
use codex_config::HooksFile;
use codex_config::types::McpServerConfig;
use codex_config::types::PluginConfig;
use codex_config::types::PluginMcpServerConfig;
use codex_connectors::parse_plugin_app_config;
use codex_connectors::parse_plugin_app_config_value;
use codex_core_skills::PluginSkillSnapshots;
use codex_core_skills::SkillMetadata;
use codex_core_skills::config_rules::SkillConfigRules;
use codex_core_skills::config_rules::resolve_disabled_skill_paths;
use codex_core_skills::config_rules::skill_config_rules_from_stack;
use codex_core_skills::loader::SkillRoot;
use codex_core_skills::loader::load_skills_from_roots;
use codex_exec_server::LOCAL_FS;
use codex_mcp::parse_plugin_mcp_config;
use codex_plugin::AppDeclaration;
use codex_plugin::LoadedPlugin;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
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
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tracing::instrument;
use tracing::warn;

const DEFAULT_SKILLS_DIR_NAME: &str = "skills";
const DEFAULT_HOOKS_CONFIG_FILE: &str = "hooks/hooks.json";
const DEFAULT_MCP_CONFIG_FILE: &str = ".mcp.json";
const DEFAULT_APP_CONFIG_FILE: &str = ".app.json";
const CONFIG_TOML_FILE: &str = "config.toml";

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum NonCuratedCacheRefreshMode {
    IfVersionChanged,
    IfContentsChanged,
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

pub fn refresh_curated_plugin_cache(
    codex_home: &Path,
    _plugin_version: &str,
    configured_curated_plugin_ids: &[PluginId],
) -> Result<bool, String> {
    // A different sync may have published since the caller's sync returned.
    // Re-read the version under the same authority as manifests and source copy.
    let _snapshot = crate::startup_sync::lock_curated_plugins_startup_sync(codex_home)?;
    let plugin_version = crate::startup_sync::read_curated_plugins_sha(codex_home)
        .ok_or_else(|| "local curated marketplace sha is not available".to_string())?;
    let cache_plugin_version = curated_plugin_cache_version(&plugin_version);
    let store = PluginStore::try_new(codex_home.to_path_buf()).map_err(|err| err.to_string())?;
    let curated_marketplace_paths = curated_marketplace_paths_for_cache_refresh(codex_home)?;
    let mut loaded_marketplace_names = HashSet::<String>::new();
    let mut marketplace_plugin_keys = HashSet::<String>::new();
    let mut plugin_sources = HashMap::<String, AbsolutePathBuf>::new();

    for curated_marketplace_path in curated_marketplace_paths {
        let (curated_marketplace, declared_names) =
            load_marketplace_with_declared_names(&curated_marketplace_path).map_err(|err| {
                format!("failed to load curated marketplace for cache refresh: {err}")
            })?;
        let marketplace_name = curated_marketplace.name;
        loaded_marketplace_names.insert(marketplace_name.clone());
        marketplace_plugin_keys.extend(
            declared_names
                .into_iter()
                .map(|name| format!("{name}@{marketplace_name}")),
        );

        for plugin in curated_marketplace.plugins {
            let plugin_id =
                PluginId::new(plugin.name.clone(), marketplace_name.clone()).map_err(|err| {
                    match err {
                        PluginIdError::Invalid(message) => {
                            format!("failed to prepare curated plugin cache refresh: {message}")
                        }
                    }
                })?;
            let plugin_key = plugin_id.as_key();
            if plugin_sources.contains_key(&plugin_key) {
                warn!(
                    plugin = %plugin.name,
                    marketplace = %marketplace_name,
                    "ignoring duplicate curated plugin entry during cache refresh"
                );
                continue;
            }
            if let MarketplacePluginSource::Local { path } = plugin.source {
                plugin_sources.insert(plugin_key, path);
            }
        }
    }

    let mut cache_refreshed = false;
    for plugin_id in configured_curated_plugin_ids {
        let plugin_key = plugin_id.as_key();
        if !marketplace_plugin_keys.contains(&plugin_key) {
            if !loaded_marketplace_names.contains(plugin_id.marketplace_name()) {
                continue;
            }
            warn!(
                plugin = %plugin_id.plugin_name(),
                marketplace = %plugin_id.marketplace_name(),
                "configured curated plugin no longer exists in curated marketplace during cache refresh"
            );
            if store.plugin_base_root(plugin_id).as_path().exists() {
                store.uninstall(plugin_id).map_err(|err| {
                    format!(
                        "failed to remove stale curated plugin cache for {}: {err}",
                        plugin_id.as_key()
                    )
                })?;
                cache_refreshed = true;
            }
            continue;
        }

        let Some(source_path) = plugin_sources.get(&plugin_key).cloned() else {
            continue;
        };

        let installed = store.read_plugin(plugin_id).map_err(|err| err.to_string())?;
        if let Some(root) = installed.root.as_ref()
            && (root == &store.plugin_root(plugin_id, &cache_plugin_version)
                || installed_tree_matches(source_path.as_path(), root.as_path(), None))
        {
            continue;
        }
        drop(installed);

        store
            .install_with_version(source_path, plugin_id.clone(), cache_plugin_version.clone())
            .map_err(|err| {
                format!(
                    "failed to refresh curated plugin cache for {}: {err}",
                    plugin_id.as_key()
                )
            })?;
        cache_refreshed = true;
    }

    Ok(cache_refreshed)
}

fn curated_marketplace_paths_for_cache_refresh(
    codex_home: &Path,
) -> Result<Vec<AbsolutePathBuf>, String> {
    let curated_marketplace_path = AbsolutePathBuf::try_from(
        codex_home
            .join(".tmp/plugins")
            .join(".agents/plugins/marketplace.json"),
    )
    .map_err(|_| "local curated marketplace is not available".to_string())?;
    let mut paths = vec![curated_marketplace_path];

    let api_marketplace_path = codex_home
        .join(".tmp/plugins")
        .join(".agents/plugins/api_marketplace.json");
    if api_marketplace_path.is_file() {
        paths.push(
            AbsolutePathBuf::try_from(api_marketplace_path)
                .map_err(|_| "local API curated marketplace is not available".to_string())?,
        );
    }

    Ok(paths)
}

pub fn curated_plugin_cache_version(plugin_version: &str) -> String {
    // Existing abbreviated directories remain readable and are replaced by the normal
    // versioned install transaction on the next refresh.
    plugin_version.to_string()
}

pub(crate) fn refresh_non_curated_plugin_cache_if_contents_changed_detailed(
    codex_home: &Path,
    additional_roots: &[AbsolutePathBuf],
    configured_plugin_keys: &[String],
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    refresh_non_curated_plugin_cache_with_mode(
        codex_home,
        additional_roots,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfContentsChanged,
    )
}

fn refresh_non_curated_plugin_cache_with_mode(
    codex_home: &Path,
    additional_roots: &[AbsolutePathBuf],
    configured_plugin_keys: &[String],
    mode: NonCuratedCacheRefreshMode,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    refresh_non_curated_plugin_cache_with_discovery(
        codex_home, configured_plugin_keys, mode, || {
            list_marketplaces_with_home(additional_roots, /*home_dir*/ None)
                .map_err(|err| format!("failed to discover marketplaces for cache refresh: {err}"))
        },
    )
}

pub(crate) fn refresh_non_curated_plugin_cache_from_marketplaces(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mut marketplaces: MarketplaceListOutcome,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    // Discovery errors were historically appended even when no configured
    // non-curated IDs required refresh. Keep them outside the lazy discovery.
    let discovery_errors = std::mem::take(&mut marketplaces.errors);
    let mut outcome = refresh_non_curated_plugin_cache_with_discovery(
        codex_home,
        configured_plugin_keys,
        NonCuratedCacheRefreshMode::IfVersionChanged,
        || Ok(marketplaces),
    )?;
    outcome.errors.extend(discovery_errors.into_iter().map(|error| NonCuratedCacheRefreshError {
        marketplace_name: error.path.display().to_string(),
        message: format!("failed to discover marketplace {}: {}", error.path.display(), error.message),
    }));
    Ok(outcome)
}

fn refresh_non_curated_plugin_cache_with_discovery(
    codex_home: &Path,
    configured_plugin_keys: &[String],
    mode: NonCuratedCacheRefreshMode,
    discover: impl FnOnce() -> Result<MarketplaceListOutcome, String>,
) -> Result<NonCuratedCacheRefreshOutcome, String> {
    let mut configured_non_curated_plugin_ids = configured_plugin_keys
        .iter()
        .filter_map(|plugin_key| match PluginId::parse(plugin_key) {
            Ok(plugin_id) if !is_openai_curated_marketplace_name(plugin_id.marketplace_name()) => {
                Some(plugin_id)
            }
            Ok(_) => None,
            Err(err) => {
                warn!(
                    plugin_key,
                    error = %err,
                    "ignoring invalid plugin key during non-curated cache refresh setup"
                );
                None
            }
        })
        .collect::<Vec<_>>();
    configured_non_curated_plugin_ids.sort_unstable_by_key(PluginId::as_key);
    if configured_non_curated_plugin_ids.is_empty() {
        return Ok(NonCuratedCacheRefreshOutcome {
            cache_refreshed: false,
            errors: Vec::new(),
        });
    }
    let configured_non_curated_plugin_keys = configured_non_curated_plugin_ids
        .iter()
        .map(PluginId::as_key)
        .collect::<HashSet<_>>();

    let store = PluginStore::try_new(codex_home.to_path_buf()).map_err(|err| err.to_string())?;
    let marketplace_outcome = discover()?;
    let mut plugin_sources = HashMap::<String, (MarketplacePluginSource, Option<String>, String, AbsolutePathBuf)>::new();

    for marketplace in marketplace_outcome.marketplaces {
        if is_openai_curated_marketplace_name(&marketplace.name) {
            continue;
        }

        for plugin in marketplace.plugins {
            let plugin_id = match PluginId::new(plugin.name.clone(), marketplace.name.clone()) {
                Ok(plugin_id) => plugin_id,
                Err(PluginIdError::Invalid(message)) => {
                    warn!(
                        plugin = plugin.name,
                        marketplace = marketplace.name,
                        error = %message,
                        "ignoring invalid plugin entry during cache refresh"
                    );
                    continue;
                }
            };
            let plugin_key = plugin_id.as_key();
            if !configured_non_curated_plugin_keys.contains(&plugin_key) {
                continue;
            }
            if plugin_sources.contains_key(&plugin_key) {
                warn!(
                    plugin = plugin.name,
                    marketplace = marketplace.name,
                    "ignoring duplicate non-curated plugin entry during cache refresh"
                );
                continue;
            }

            let manifest_fallback = plugin
                .manifest_fallback
                .as_ref()
                .and_then(|fallback| fallback.contents_if_has_metadata())
                .map(str::to_string);
            plugin_sources.insert(plugin_key, (
                plugin.source, manifest_fallback, marketplace.source_identity.clone(), marketplace.path.clone(),
            ));
        }
    }

    let mut cache_refreshed = false;
    let mut refresh_errors = marketplace_outcome
        .errors
        .into_iter()
        .map(|error| NonCuratedCacheRefreshError {
            marketplace_name: error.path.display().to_string(),
            message: format!(
                "failed to discover marketplace {}: {}",
                error.path.display(),
                error.message
            ),
        })
        .collect::<Vec<_>>();
    // One successful observation of a network Git selector is enough for the
    // warm candidates in this refresh. The per-plugin checks below still bind
    // the exact subpath, fallback manifest, and installed publication.
    let mut git_observations = HashMap::new();
    for plugin_id in configured_non_curated_plugin_ids {
        let plugin_key = plugin_id.as_key();
        let Some((source, manifest_fallback_contents, source_identity, marketplace_path)) = plugin_sources.get(&plugin_key).cloned()
        else {
            warn!(
                plugin = plugin_key,
                "configured plugin has no usable source in discovered marketplaces"
            );
            continue;
        };
        let refresh_result = (|| -> Result<bool, String> {
            let validate = || {
                lease_current_marketplace_plugin(
                    codex_home,
                    &plugin_id,
                    &marketplace_path,
                    &source,
                    &source_identity,
                    manifest_fallback_contents.as_deref(),
                )
            };
            let mut lease = Some(validate()?);
            // Use proof attached to the committed installation, not the configured
            // selector or the plugin.json version. Unbound legacy installs use the
            // same materialize-and-compare path as before.
            let recorded_revision = if source.is_install_materialized() {
                let installed = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
                if installed.root.is_some() && installed.matches_marketplace_source(&source_identity) {
                    installed.plugin_source_revision().map(str::to_string)
                } else {
                    None
                }
            } else {
                None
            };
            // Local directories and local Git URLs may be inside the live
            // checkout. Network Git/npm staging needs no live checkout.
            let lease_for_materialization =
                source_needs_marketplace_lease_during_materialization(&source);
            if !lease_for_materialization {
                drop(lease.take());
            }
            let git_observation_key = refresh_git_observation_key(&source, &source_identity);
            if let Some(recorded_revision) = recorded_revision
                && let Some(revision) = observe_refresh_plugin_source_revision(
                    codex_home, &source, git_observation_key.as_ref(), &mut git_observations,
                )
                && let Some(identity) =
                    revision.identity(&source, manifest_fallback_contents.as_deref())
                && identity == recorded_revision
            {
                // The catalog and installed publication may have changed during
                // the probe. Confirm both again before skipping installation.
                if lease.is_none() {
                    lease = Some(validate()?);
                }
                let installed = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
                if installed.root.is_some()
                    && installed.matches_marketplace_source(&source_identity)
                    && installed.plugin_source_revision() == Some(identity.as_str())
                {
                    return Ok(false);
                }
                if !lease_for_materialization {
                    drop(lease.take());
                }
            }
            // Materialization can observe a newer tip. Do not let a later
            // candidate skip installation based on the pre-checkout observation.
            if let Some(key) = &git_observation_key {
                git_observations.remove(key);
            }
            let materialized = materialize_marketplace_plugin_source(codex_home, &source)
                .map_err(|err| format!("failed to materialize plugin source for {plugin_key}: {err}"))?;
            let has_verified_remote_revision = materialized.source_revision.is_some();
            let plugin_source_revision = materialized.plugin_source_revision_identity(
                &source,
                manifest_fallback_contents.as_deref(),
            );
            let _marketplace_lease = match lease {
                Some(lease) => lease,
                None => validate()?,
            };
            let source_path = materialized.path;
            let plugin_version = match manifest_fallback_contents.as_deref() {
                Some(manifest_contents) => plugin_version_for_source_with_fallback_manifest(
                    source_path.as_path(),
                    manifest_contents,
                ),
                None => plugin_version_for_source(source_path.as_path()),
            }
            .map_err(|err| format!("failed to read plugin version for {plugin_key}: {err}"))?;

            let current = store.read_plugin(&plugin_id).map_err(|err| err.to_string())?;
            if current.matches_marketplace_source(&source_identity)
                && let Some(root) = current.root.as_ref()
            {
                let observed_same_revision = plugin_source_revision
                    .as_deref()
                    .is_some_and(|revision| current.plugin_source_revision() == Some(revision));
                let unchanged = observed_same_revision
                    || match mode {
                        // Local paths and unproven remote selectors retain their
                        // existing manifest-version refresh semantics.
                        NonCuratedCacheRefreshMode::IfVersionChanged
                            if !has_verified_remote_revision =>
                        {
                            root == &store.plugin_root(&plugin_id, &plugin_version)
                        }
                        _ => installed_tree_matches(
                            source_path.as_path(),
                            root.as_path(),
                            manifest_fallback_contents.as_deref(),
                        ),
                    };
                if unchanged {
                    let observed = if !observed_same_revision {
                        current.installation_id.clone()
                    } else {
                        None
                    };
                    // Preserve the active root and capability identity while
                    // backfilling older or source-equivalent publications.
                    drop(current);
                    if let (Some(expected), Some(revision)) =
                        (observed.as_deref(), plugin_source_revision.as_deref())
                        && let Err(err) = store.record_plugin_source_revision_if_current(
                            &plugin_id, expected, revision,
                        )
                    {
                        tracing::debug!(plugin = plugin_key, error = %err, "could not record unchanged plugin source revision");
                    }
                    return Ok(false);
                }
            }
            drop(current);

            let mut pending = match manifest_fallback_contents.as_deref() {
                Some(manifest_contents) => store.begin_install_with_version_and_fallback_manifest(
                    source_path,
                    plugin_id.clone(),
                    plugin_version,
                    manifest_contents,
                ),
                None => store.begin_install_with_version(source_path, plugin_id.clone(), plugin_version),
            }
            .map_err(|err| format!("failed to refresh plugin cache for {plugin_key}: {err}"))?;
            pending.bind_marketplace_source(&source_identity).map_err(|err| err.to_string())?;
            if let Some(identity) = plugin_source_revision.as_deref() {
                pending
                    .bind_marketplace_plugin_source_revision(identity)
                    .map_err(|err| err.to_string())?;
            }
            pending.commit().map_err(|err| format!("failed to commit plugin cache for {plugin_key}: {err}"))?;
            Ok(true)
        })();
        match refresh_result {
            Ok(refreshed) => cache_refreshed |= refreshed,
            Err(message) => refresh_errors.push(NonCuratedCacheRefreshError {
                marketplace_name: plugin_id.marketplace_name().to_string(),
                message,
            }),
        }
    }

    Ok(NonCuratedCacheRefreshOutcome {
        cache_refreshed,
        errors: refresh_errors,
    })
}

fn source_needs_marketplace_lease_during_materialization(source: &MarketplacePluginSource) -> bool {
    match source {
        MarketplacePluginSource::Local { .. } => true,
        MarketplacePluginSource::Git { url, .. } => {
            url.starts_with("file://") || Path::new(url).has_root()
        }
        MarketplacePluginSource::Npm { .. } => false,
    }
}

fn lease_current_marketplace_plugin(
    codex_home: &Path,
    plugin_id: &PluginId,
    marketplace_path: &AbsolutePathBuf,
    source: &MarketplacePluginSource,
    source_identity: &str,
    fallback_manifest: Option<&str>,
) -> Result<fs::File, String> {
    // The selected declaration must still belong to the admitted marketplace
    // and carry the same materialization and fallback inputs.
    let lease = crate::installed_marketplaces::try_lock_marketplace_operation(
        codex_home,
        plugin_id.marketplace_name(),
    )
    .map_err(|err| format!("marketplace operation is busy or unavailable: {err}"))?;
    let current = crate::marketplace::load_marketplace_for_plugin(
        marketplace_path,
        plugin_id.plugin_name(),
    )
    .map_err(|err| err.to_string())?;
    let plugin_key = plugin_id.as_key();
    let current_plugin = current
        .plugins
        .iter()
        .find(|plugin| plugin.name == plugin_id.plugin_name())
        .ok_or_else(|| format!("marketplace plugin `{plugin_key}` changed during refresh; retry"))?;
    if current.name != plugin_id.marketplace_name()
        || current.source_identity != source_identity
        || &current_plugin.source != source
        || current_plugin
            .manifest_fallback
            .as_ref()
            .and_then(|fallback| fallback.contents_if_has_metadata())
            != fallback_manifest
    {
        return Err(format!("marketplace source for `{plugin_key}` changed during refresh; retry"));
    }
    Ok(lease)
}

/// An unchanged checkout should keep its existing versioned root, including
/// roots installed before refreshes used content comparison. Compare against
/// Store's copy inputs; its generated fallback file is the one extra output.
fn installed_tree_matches(source: &Path, installed: &Path, fallback: Option<&str>) -> bool {
    let fallback = fallback.filter(|_| find_plugin_manifest_path(source).is_none());
    let mut budget = PluginTreeComparisonBudget {
        entries: 100_000,
        bytes: 4 * 1024 * 1024 * 1024,
    };
    match compare_plugin_tree(source, installed, fallback, 0, &mut budget) {
        Ok(equal) => equal,
        // If we cannot establish equality, let the normal install transaction
        // validate the candidate. Never suppress a repair based on a partial read.
        Err(err) => {
            tracing::debug!(error = %err, "failed to compare installed marketplace plugin tree");
            false
        }
    }
}

struct PluginTreeComparisonBudget {
    entries: usize,
    bytes: u64,
}

fn compare_plugin_tree(
    source: &Path,
    installed: &Path,
    fallback: Option<&str>,
    depth: usize,
    budget: &mut PluginTreeComparisonBudget,
) -> io::Result<bool> {
    if depth > 128 {
        return Ok(false);
    }
    let mut remaining = HashSet::new();
    for entry in fs::read_dir(installed)? {
        if budget.entries == 0 {
            return Ok(false);
        }
        budget.entries -= 1;
        remaining.insert(entry?.file_name());
    }

    let has_fallback_dir = depth == 0 && fallback.is_some();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if !remaining.remove(&name) {
            return Ok(false);
        }
        let installed_entry = installed.join(&name);
        let installed_metadata = fs::symlink_metadata(&installed_entry)?;
        let source_type = entry.file_type()?;
        if has_fallback_dir && name == ".codex-plugin" && !source_type.is_dir() {
            return Ok(false);
        }
        let matches = if source_type.is_dir() && installed_metadata.is_dir() {
            // Only the top-level .codex-plugin directory may gain a file.
            let nested_fallback = if has_fallback_dir && name == ".codex-plugin" {
                fallback
            } else {
                None
            };
            compare_plugin_tree(
                &entry.path(),
                &installed_entry,
                nested_fallback,
                depth + 1,
                budget,
            )?
        } else if source_type.is_file() && installed_metadata.is_file() {
            let metadata = entry.metadata()?;
            let file_size = metadata.len();
            if file_size != installed_metadata.len()
                || file_size > budget.bytes
                || !copied_file_permissions_match(&metadata, &installed_metadata)
            {
                return Ok(false);
            }
            budget.bytes -= file_size;
            plugin_files_match(&entry.path(), &installed_entry, file_size)?
        } else {
            false
        };
        if !matches {
            return Ok(false);
        }
    }

    if let Some(contents) = fallback {
        if depth == 0 && remaining.remove(std::ffi::OsStr::new(".codex-plugin")) {
            let dir = installed.join(".codex-plugin");
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Ok(false);
            }
            let mut entries = fs::read_dir(&dir)?;
            if entries.next().transpose()?.is_none_or(|entry| entry.file_name() != "plugin.json")
                || entries.next().transpose()?.is_some()
                || !fallback_manifest_matches(&dir.join("plugin.json"), contents)?
            {
                return Ok(false);
            }
        } else if depth == 1
            && (!remaining.remove(std::ffi::OsStr::new("plugin.json"))
                || !fallback_manifest_matches(&installed.join("plugin.json"), contents)?)
        {
            return Ok(false);
        }
    }
    Ok(remaining.is_empty())
}

fn copied_file_permissions_match(source: &fs::Metadata, installed: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (source.permissions().mode() & 0o7777) == (installed.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        source.permissions().readonly() == installed.permissions().readonly()
    }
}

fn plugin_files_match(source: &Path, installed: &Path, size: u64) -> io::Result<bool> {
    let mut left = fs::File::open(source)?;
    let mut right = fs::File::open(installed)?;
    let mut left_bytes = [0; 8 * 1024];
    let mut right_bytes = [0; 8 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let chunk = remaining.min(left_bytes.len() as u64) as usize;
        left.read_exact(&mut left_bytes[..chunk])?;
        right.read_exact(&mut right_bytes[..chunk])?;
        if left_bytes[..chunk] != right_bytes[..chunk] {
            return Ok(false);
        }
        remaining -= chunk as u64;
    }
    Ok(left.read(&mut left_bytes[..1])? == 0 && right.read(&mut right_bytes[..1])? == 0)
}

fn fallback_manifest_matches(installed: &Path, contents: &str) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(installed)?;
    if !metadata.is_file() || metadata.len() != contents.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(contents.len());
    fs::File::open(installed)?
        .take(contents.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == contents.as_bytes())
}

fn configured_plugins_from_user_config_value(
    user_config: &toml::Value,
) -> HashMap<String, PluginConfig> {
    let Some(plugins_value) = user_config.get("plugins") else {
        return HashMap::new();
    };
    match plugins_value.clone().try_into() {
        Ok(plugins) => plugins,
        Err(err) => {
            warn!("invalid plugins config: {err}");
            HashMap::new()
        }
    }
}

fn configured_plugins_from_codex_home(
    codex_home: &Path,
    read_error_message: &str,
    parse_error_message: &str,
) -> HashMap<String, PluginConfig> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let user_config = match fs::read_to_string(&config_path) {
        Ok(user_config) => user_config,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(err) => {
            warn!(
                path = %config_path.display(),
                error = %err,
                "{read_error_message}"
            );
            return HashMap::new();
        }
    };

    let user_config = match toml::from_str::<toml::Value>(&user_config) {
        Ok(user_config) => user_config,
        Err(err) => {
            warn!(
                path = %config_path.display(),
                error = %err,
                "{parse_error_message}"
            );
            return HashMap::new();
        }
    };

    configured_plugins_from_user_config_value(&user_config)
}

fn configured_plugin_ids(
    configured_plugins: HashMap<String, PluginConfig>,
    invalid_plugin_key_message: &str,
) -> Vec<PluginId> {
    configured_plugins
        .into_keys()
        .filter_map(|plugin_key| match PluginId::parse(&plugin_key) {
            Ok(plugin_id) => Some(plugin_id),
            Err(err) => {
                warn!(
                    plugin_key,
                    error = %err,
                    "{invalid_plugin_key_message}"
                );
                None
            }
        })
        .collect()
}

fn curated_plugin_ids_from_config_keys(
    configured_plugins: HashMap<String, PluginConfig>,
) -> Vec<PluginId> {
    let mut configured_curated_plugin_ids = configured_plugin_ids(
        configured_plugins,
        "ignoring invalid configured plugin key during curated sync setup",
    )
    .into_iter()
    .filter(|plugin_id| is_openai_curated_marketplace_name(plugin_id.marketplace_name()))
    .collect::<Vec<_>>();
    configured_curated_plugin_ids.sort_unstable_by_key(PluginId::as_key);
    configured_curated_plugin_ids
}

pub fn configured_curated_plugin_ids_from_codex_home(codex_home: &Path) -> Vec<PluginId> {
    curated_plugin_ids_from_config_keys(configured_plugins_from_codex_home(
        codex_home,
        "failed to read user config while refreshing curated plugin cache",
        "failed to parse user config while refreshing curated plugin cache",
    ))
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
    retryable_failure: bool,
}

impl PluginSkillInventory {
    pub(crate) fn has_enabled_skills(&self, skill_config_rules: &SkillConfigRules) -> bool {
        contains_enabled_skill(
            &self.skills,
            &resolve_disabled_skill_paths(&self.skills, skill_config_rules),
        )
    }

    fn resolve(mut self, skill_config_rules: &SkillConfigRules) -> ResolvedPluginSkills {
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
            warn!("failed to discover plugin skill roots: {err}");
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

async fn load_plugin_skill_inventory_from_roots(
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

fn plugin_skill_roots(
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
            warn!(error = %err, "failed to inspect plugin app paths");
            Vec::new()
        }
        Err(err) => {
            warn!(error = %err, "failed to inspect plugin app manifest");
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

async fn discover_plugin_apps_from_manifest(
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
            warn!(error = %err, "failed to inspect plugin app paths");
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
struct PluginHookDiscovery {
    sources: Vec<PluginHookSource>,
    warnings: Vec<String>,
    retryable_failure: bool,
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

fn discover_plugin_hooks(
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
struct PluginAppDiscovery {
    apps: Vec<AppDeclaration>,
    warnings: Vec<String>,
    retryable_failure: bool,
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
        warn!(error = %err, "failed to inspect plugin capabilities");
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
            warn!(error = %err, "failed to inspect plugin MCP manifest");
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

async fn discover_plugin_mcp_servers_from_manifest(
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
                warn!(error = %err, "failed to inspect plugin MCP paths");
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
struct PluginMcpDiscovery {
    mcp_servers: HashMap<String, McpServerConfig>,
    warnings: Vec<String>,
    retryable_failure: bool,
}

#[derive(Debug)]
pub struct MaterializedMarketplacePluginSource {
    pub path: AbsolutePathBuf,
    source_revision: Option<MarketplacePluginSourceRevision>,
    _tempdir: Option<TempDir>,
}

impl MaterializedMarketplacePluginSource {
    pub(crate) fn plugin_source_revision_identity(
        &self,
        source: &MarketplacePluginSource,
        manifest_fallback: Option<&str>,
    ) -> Option<String> {
        self.source_revision.as_ref()?.identity(source, manifest_fallback)
    }
}

#[derive(Debug)]
enum MarketplacePluginSourceRevision {
    Git(String),
    Npm(String),
}

impl MarketplacePluginSourceRevision {
    fn identity(&self, source: &MarketplacePluginSource, fallback: Option<&str>) -> Option<String> {
        const MAX_IDENTITY_BYTES: usize = 16 * 1024;
        if fallback.is_some_and(|contents| contents.len() > MAX_IDENTITY_BYTES) {
            return None;
        }
        // Persist separate, versioned proof of the input artifact. Leave out
        // declarations carrying potentially sensitive URI components; they can
        // still materialize and install normally without an optimization key.
        let identity = match (self, source) {
            (
                Self::Git(revision),
                MarketplacePluginSource::Git { url, path, ref_name, sha },
            ) if revision_identity_url_safe(url) => {
                serde_json::to_string(&("git1", url, path, ref_name, sha, revision, fallback))
            }
            (
                Self::Npm(integrity),
                MarketplacePluginSource::Npm { package, version, registry },
            ) if registry.as_deref().is_none_or(revision_identity_url_safe) => {
                serde_json::to_string(&("npm1", package, version, registry, integrity, fallback))
            }
            _ => return None,
        }
        .ok()?;
        (identity.len() <= MAX_IDENTITY_BYTES).then_some(identity)
    }
}

fn revision_identity_url_safe(url: &str) -> bool {
    url::Url::parse(url).map_or(true, |url| {
        url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (!matches!(url.scheme(), "http" | "https") || url.username().is_empty())
    })
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RefreshGitObservationKey {
    url: String,
    ref_name: Option<String>,
    marketplace_source: String,
}

fn refresh_git_observation_key(
    source: &MarketplacePluginSource,
    marketplace_source: &str,
) -> Option<RefreshGitObservationKey> {
    let MarketplacePluginSource::Git { url, ref_name, sha: None, .. } = source else {
        return None;
    };
    // Exact URL and selector only. Do not memoize local checkout observations
    // or sources whose upstream identity is ineligible for persisted proof.
    if !is_network_git_source(url) || !revision_identity_url_safe(url) {
        return None;
    }
    Some(RefreshGitObservationKey {
        url: url.clone(),
        ref_name: ref_name.clone(),
        marketplace_source: marketplace_source.to_owned(),
    })
}

fn is_network_git_source(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https" | "ssh" | "git") && url.has_host()
    })
}

fn observe_refresh_plugin_source_revision(
    codex_home: &Path,
    source: &MarketplacePluginSource,
    key: Option<&RefreshGitObservationKey>,
    observations: &mut HashMap<RefreshGitObservationKey, String>,
) -> Option<MarketplacePluginSourceRevision> {
    if let Some(revision) = key.and_then(|key| observations.get(key)) {
        return Some(MarketplacePluginSourceRevision::Git(revision.clone()));
    }
    let revision = observe_marketplace_plugin_source_revision(codex_home, source)?;
    if let (Some(key), MarketplacePluginSourceRevision::Git(revision)) = (key, &revision) {
        observations.insert(key.clone(), revision.clone());
    }
    Some(revision)
}

fn observe_marketplace_plugin_source_revision(
    codex_home: &Path,
    source: &MarketplacePluginSource,
) -> Option<MarketplacePluginSourceRevision> {
    match source {
        MarketplacePluginSource::Git { url, ref_name, sha, .. } => {
            let revision = if let Some(sha) = sha.as_deref() {
                is_full_git_plugin_revision(sha).then(|| sha.to_ascii_lowercase())?
            } else {
                git_plugin_remote_revision(url, ref_name.as_deref())?
            };
            Some(MarketplacePluginSourceRevision::Git(revision))
        }
        MarketplacePluginSource::Npm { package, version, registry } => {
            npm_remote_plugin_integrity(codex_home, package, version.as_deref(), registry.as_deref())
                .map(MarketplacePluginSourceRevision::Npm)
        }
        MarketplacePluginSource::Local { .. } => None,
    }
}

pub fn materialize_marketplace_plugin_source(
    codex_home: &Path,
    source: &MarketplacePluginSource,
) -> Result<MaterializedMarketplacePluginSource, String> {
    match source {
        MarketplacePluginSource::Local { path } => Ok(MaterializedMarketplacePluginSource {
            path: path.clone(),
            source_revision: None,
            _tempdir: None,
        }),
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => {
            let staging_root = codex_home.join("plugins/.marketplace-plugin-source-staging");
            fs::create_dir_all(&staging_root).map_err(|err| {
                format!(
                    "failed to create marketplace plugin source staging directory {}: {err}",
                    staging_root.display()
                )
            })?;
            let tempdir = tempfile::Builder::new()
                .prefix("marketplace-plugin-source-")
                .tempdir_in(&staging_root)
                .map_err(|err| {
                    format!(
                        "failed to create marketplace plugin source staging directory in {}: {err}",
                        staging_root.display()
                    )
                })?;
            let checkout = clone_git_plugin_source(
                url,
                ref_name.as_deref(),
                sha.as_deref(),
                path.as_deref(),
                tempdir.path(),
            )?;
            let source_revision = run_git_with_timeout(
                &["rev-parse", "--verify", "HEAD"],
                Some(checkout.as_path()),
                std::time::Duration::from_secs(15),
            )
            .ok()
            .and_then(|output| parse_git_plugin_revision(&output.stdout))
            .map(MarketplacePluginSourceRevision::Git);
            let path = path.as_deref().map_or(checkout.clone(), |path| checkout.join(path));
            let path = AbsolutePathBuf::try_from(path).map_err(|err| {
                format!("failed to resolve materialized plugin source path: {err}")
            })?;
            Ok(MaterializedMarketplacePluginSource {
                path,
                source_revision,
                _tempdir: Some(tempdir),
            })
        }
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => {
            let (path, tempdir, integrity) = materialize_npm_plugin_source(
                codex_home,
                package,
                version.as_deref(),
                registry.as_deref(),
            )?;
            Ok(MaterializedMarketplacePluginSource {
                path,
                source_revision: Some(MarketplacePluginSourceRevision::Npm(integrity)),
                _tempdir: Some(tempdir),
            })
        }
    }
}

fn git_plugin_remote_revision(url: &str, selector: Option<&str>) -> Option<String> {
    let name = selector.unwrap_or("HEAD");
    let candidates = if name == "HEAD"
        || name.starts_with("refs/heads/")
        || name.starts_with("refs/tags/")
    {
        vec![name.to_string()]
    } else if !name.starts_with("refs/")
        && !name.starts_with("origin/")
        && !name.starts_with("remotes/")
        && !matches!(name, "FETCH_HEAD" | "ORIG_HEAD" | "MERGE_HEAD" | "REBASE_HEAD" | "AUTO_MERGE")
        && !(name.len() >= 4 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
        })
    {
        vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")]
    } else {
        // Relative revisions, object abbreviations and local tracking refs are
        // interpreted by checkout, not by the server's advertised ref list.
        return None;
    };
    let peeled_tags = candidates
        .iter()
        .filter(|candidate| candidate.starts_with("refs/tags/"))
        .map(|candidate| format!("{candidate}^{{}}"))
        .collect::<Vec<_>>();
    let mut args = vec!["ls-remote", "--", url];
    args.extend(candidates.iter().chain(peeled_tags.iter()).map(String::as_str));
    let output = run_git_with_timeout(&args, None, std::time::Duration::from_secs(15)).ok()?;
    let refs = std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(revision, name)| (name, revision))
        .collect::<HashMap<_, _>>();
    let mut selected: Option<String> = None;
    for candidate in candidates {
        let peeled = format!("{candidate}^{{}}");
        if let Some(revision) = refs.get(peeled.as_str()).or_else(|| refs.get(candidate.as_str())) {
            let revision = parse_git_plugin_revision(revision.as_bytes())?;
            // A short name can be a branch and a tag. Keep checkout as the
            // authority rather than guessing when those commits differ.
            if selected.as_ref().is_some_and(|selected| selected != &revision) {
                return None;
            }
            selected = Some(revision);
        }
    }
    selected
}

fn clone_git_plugin_source(
    url: &str,
    ref_name: Option<&str>,
    sha: Option<&str>,
    sparse_checkout_path: Option<&str>,
    staging_root: &Path,
) -> Result<std::path::PathBuf, String> {
    let target = sha.or(ref_name);
    if target.is_some_and(|target| target.starts_with('-')) {
        return Err("Git plugin selector must not start with '-'".to_string());
    }
    let pattern = sparse_checkout_path.and_then(|path| {
        // Normalize separators and redundant current-directory components.
        let path = Path::new(path)
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if path.is_empty() {
            return None; // "." selects the complete checkout.
        }
        // Non-cone sparse checkout consumes gitignore patterns, not literal paths.
        let mut pattern = String::from("/");
        for ch in path.chars() {
            if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '!' | '#' | ' ') {
                pattern.push('\\');
            }
            pattern.push(ch);
        }
        pattern.push('/');
        Some(pattern)
    });
    // Preserve Git checkout's existing interpretation of arbitrary selectors.
    // In particular, clone --branch could choose a branch where checkout of a
    // full clone would have selected a tag with the same short name.
    if target.is_none()
        || target == Some("HEAD")
        || sha.is_some_and(is_full_git_plugin_revision)
        || target.is_some_and(|target| target.starts_with("refs/heads/"))
    {
        let shallow_checkout = staging_root.join("shallow");
        // Older Git/server versions may not support targeted or shallow
        // acquisition. Retry Git status failures in a fresh destination, but
        // avoid repeating a runner timeout.
        match checkout_git_plugin_source(url, target, pattern.as_deref(), &shallow_checkout, true) {
            Ok(()) => return Ok(shallow_checkout),
            Err(GitPluginCommandError::Runner(message)) => return Err(message),
            Err(GitPluginCommandError::Exit(message)) => {
                tracing::debug!(error = %message, "falling back to full Git plugin checkout");
            }
        }
    }
    let full_checkout = staging_root.join("full");
    checkout_git_plugin_source(url, target, pattern.as_deref(), &full_checkout, false)
        .map_err(GitPluginCommandError::into_message)?;
    Ok(full_checkout)
}

fn checkout_git_plugin_source(
    url: &str,
    target: Option<&str>,
    sparse_pattern: Option<&str>,
    destination: &Path,
    shallow: bool,
) -> Result<(), GitPluginCommandError> {
    let mut args = vec!["clone"];
    if sparse_pattern.is_some() {
        args.extend(["--filter=blob:none", "--sparse"]);
    }
    if target.is_some() || sparse_pattern.is_some() {
        args.push("--no-checkout");
    }
    let revision;
    if shallow {
        args.extend(["--depth=1", "--no-local"]);
        if let Some(target) = target.filter(|target| is_full_git_plugin_revision(target)) {
            revision = format!("--revision={target}");
            args.push(&revision);
        } else if let Some(branch) = target.and_then(|target| target.strip_prefix("refs/heads/")) {
            args.extend(["--branch", branch, "--single-branch"]);
        }
    }
    let destination_arg = destination.to_string_lossy();
    args.extend(["--", url, destination_arg.as_ref()]);
    run_git(&args, /*cwd*/ None)?;
    if let Some(pattern) = sparse_pattern {
        run_git(&["sparse-checkout", "set", "--no-cone", "--", pattern], Some(destination))?;
    }
    if let Some(target) = target {
        if let Some(branch) = target.strip_prefix("refs/heads/") {
            // Resolve the remote tracking ref explicitly even in a full clone,
            // where only the default branch has a local refs/heads entry.
            let remote = format!("refs/remotes/origin/{branch}");
            run_git(&["checkout", "--detach", &remote, "--"], Some(destination))?;
        } else {
            run_git(&["checkout", target, "--"], Some(destination))?;
        }
    } else if sparse_pattern.is_some() {
        run_git(&["checkout"], Some(destination))?;
    }
    Ok(())
}

fn parse_git_plugin_revision(output: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(output).ok()?.trim();
    is_full_git_plugin_revision(value).then(|| value.to_ascii_lowercase())
}

fn is_full_git_plugin_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

enum GitPluginCommandError {
    Exit(String),
    Runner(String),
}

impl GitPluginCommandError {
    fn into_message(self) -> String {
        match self {
            GitPluginCommandError::Exit(message) | GitPluginCommandError::Runner(message) => message,
        }
    }
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<std::process::Output, GitPluginCommandError> {
    run_git_with_timeout(args, cwd, std::time::Duration::from_secs(120))
}

fn run_git_with_timeout(
    args: &[&str],
    cwd: Option<&Path>,
    timeout: std::time::Duration,
) -> Result<std::process::Output, GitPluginCommandError> {
    let mut command = Command::new("git");
    for name in crate::startup_sync::REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES {
        command.env_remove(name);
    }
    command.args(args);
    command.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    // Do not embed the URL or argument string in command errors.
    let context = format!("git {}", args.first().copied().unwrap_or("plugin source"));
    let output = crate::startup_sync::run_git_command_with_timeout(
        &mut command,
        &context,
        timeout,
    )
    .map_err(|err| GitPluginCommandError::Runner(plugin_source_runner_error(&context, &err)))?;
    if output.status.success() {
        return Ok(output);
    }
    Err(GitPluginCommandError::Exit(plugin_source_exit_error(&context, &output)))
}

pub(crate) fn plugin_source_exit_error(context: &str, output: &std::process::Output) -> String {
    tracing::trace!(
        target: "codex_core_plugins::source_diagnostics",
        command = context,
        status = %output.status,
        stdout = %String::from_utf8_lossy(&output.stdout),
        stderr = %String::from_utf8_lossy(&output.stderr),
        "full marketplace plugin subprocess diagnostics",
    );
    format!(
        "{context} failed with status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        plugin_source_diagnostic_excerpt(&output.stdout),
        plugin_source_diagnostic_excerpt(&output.stderr),
    )
}

pub(crate) fn plugin_source_runner_error(context: &str, err: &str) -> String {
    tracing::trace!(
        target: "codex_core_plugins::source_diagnostics",
        command = context,
        error = err,
        "full marketplace plugin subprocess runner diagnostics",
    );
    plugin_source_diagnostic_excerpt(err.as_bytes())
}

fn plugin_source_diagnostic_excerpt(bytes: &[u8]) -> String {
    const EXCERPT_BYTES: usize = 1024;
    if bytes.len() <= EXCERPT_BYTES {
        return String::from_utf8_lossy(bytes).trim().to_string();
    }
    let half = EXCERPT_BYTES / 2;
    format!(
        "{}\n… {} bytes omitted …\n{}",
        String::from_utf8_lossy(&bytes[..half]).trim(),
        bytes.len() - EXCERPT_BYTES,
        String::from_utf8_lossy(&bytes[bytes.len() - half..]).trim(),
    )
}
