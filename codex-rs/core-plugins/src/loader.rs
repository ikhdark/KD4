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
use codex_plugin::LoadedPlugin;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use std::collections::HashMap;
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
use capabilities::discover_plugin_apps_from_manifest;
use capabilities::discover_plugin_hooks;
use capabilities::discover_plugin_mcp_servers_from_manifest;
pub(crate) use capabilities::load_plugin_apps_from_manifest;
pub use capabilities::load_plugin_hooks;
pub(crate) use capabilities::load_plugin_mcp_servers_from_manifest;
pub use capabilities::plugin_app_declarations_from_value;
pub use capabilities::plugin_capability_summary_from_root;
pub use materialize::MaterializedMarketplacePluginSource;
pub use materialize::materialize_marketplace_plugin_source;

/// Hook declarations and warnings projected from the active plugin load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginHookLoadOutcome {
    pub hook_sources: Vec<PluginHookSource>,
    pub hook_load_warnings: Vec<String>,
}

pub(crate) struct LoadedPlugins {
    pub(crate) plugins: Vec<LoadedPlugin<McpServerConfig>>,
    pub(crate) remote_ids: HashMap<String, String>,
    pub(crate) retryable_failure: bool,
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
    extra_plugins: ProjectedPlugins,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> Result<LoadedPlugins, String> {
    let ProjectedPlugins { configs, mut leases, remote_ids, mut retryable_failure } = extra_plugins;
    let stack_for_config = config_layer_stack.clone();
    let store_for_config = store.clone();
    let (configured_plugins, marketplace_sources) = tokio::task::spawn_blocking(move || {
        let marketplace_config = stack_for_config.effective_config();
        let configured = configured_plugins_from_stack(&stack_for_config, store_for_config.codex_home().as_path());
        let configured_plugins = merge_configured_plugins_with_remote_installed(
            configured,
            configs,
            marketplace_config.get("plugins").and_then(toml::Value::as_table),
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
        (configured_plugins, marketplace_sources)
    })
    .await
    .map_err(|err| format!("failed to resolve configured plugins: {err}"))?;

    const MAX_CONCURRENT_PLUGIN_LOADS: usize = 4;
    let plugin_count = configured_plugins.len();
    let mut configured = configured_plugins.into_iter().enumerate();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut completed = Vec::with_capacity(plugin_count);
    loop {
        while in_flight.len() < MAX_CONCURRENT_PLUGIN_LOADS {
            let Some((index, (configured_name, plugin))) = configured.next() else {
                break;
            };
            let expected_source = PluginId::parse(&configured_name)
                .ok()
                .filter(|_| !remote_ids.contains_key(&configured_name))
                .and_then(|id| marketplace_sources.get(id.marketplace_name()).cloned());
            let store = store.clone();
            let lease = leases.remove(&configured_name);
            in_flight.spawn(async move {
                let (plugin, retryable_failure) = load_plugin(
                    configured_name, &plugin, &store, expected_source, lease,
                ).await;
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
    let plugins = completed
        .into_iter()
        .map(|(_, plugin)| plugin)
        .collect::<Vec<_>>();
    Ok(LoadedPlugins {
        plugins,
        remote_ids,
        retryable_failure,
    })
}

fn remote_plugin_key(key: &str) -> bool {
    PluginId::parse(key).is_ok_and(|id| crate::remote::is_remote_marketplace(id.marketplace_name()))
}

fn merge_configured_plugins_with_remote_installed(
    mut configured_plugins: HashMap<String, PluginConfig>,
    extra_plugins: HashMap<String, PluginConfig>,
    settings: Option<&toml::Table>,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> HashMap<String, PluginConfig> {
    // Local settings can restrict an admitted remote installation, never admit one.
    let mut extra_plugins = extra_plugins;
    for (key, remote) in &mut extra_plugins {
        // Local source policy filters admission, not restrictions on verified bundles.
        if let Some(settings) = settings {
            let mut overlays = settings.iter().filter(|(name, _)| name.eq_ignore_ascii_case(key));
            if let Some((_, value)) = overlays.next() {
                match value.clone().try_into::<PluginConfig>() {
                    Ok(config) if overlays.next().is_none() => {
                        remote.enabled &= config.enabled;
                        remote.mcp_servers = config.mcp_servers;
                    }
                    _ => remote.enabled = false,
                }
            }
        }
    }
    configured_plugins.retain(|key, _| !extra_plugins.contains_key(key));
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
        let remote_curated_plugin_name = PluginId::parse(&plugin_key).ok()
            .filter(|id| id.marketplace_name() == REMOTE_GLOBAL_MARKETPLACE_NAME)
            .map(|id| id.plugin_name().to_owned());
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

/// A verified remote projection owns the exact committed publications it admitted.
/// Keep each lease until its corresponding capability load finishes.
#[derive(Default)]
pub(crate) struct ProjectedPlugins {
    configs: HashMap<String, PluginConfig>,
    leases: HashMap<String, crate::store::PluginReadLease>,
    remote_ids: HashMap<String, String>,
    pub(crate) retryable_failure: bool,
}

pub(crate) fn project_remote_installed_plugins(
    plugins: &[RemoteInstalledPlugin],
    store: &PluginStore,
) -> ProjectedPlugins {
    remote_installed_plugin_seed_to_config(
        &crate::remote::remote_installed_plugins_seed_entries(plugins),
        store,
    )
}

/// Projects a persisted remote installed seed exactly as an observed set.
pub(crate) fn remote_installed_plugin_seed_to_config(
    plugins: &[RemoteInstalledPluginSeedEntry],
    store: &PluginStore,
) -> ProjectedPlugins {
    let mut projected = ProjectedPlugins::default();
    for entry in plugins {
        let Ok(id) = PluginId::new(entry.name.clone(), entry.marketplace_name.clone()) else {
            warn!(plugin = %entry.name, remote_id = %entry.id, "ignoring invalid remote installed plugin name");
            continue;
        };
        if !crate::remote::is_remote_marketplace(id.marketplace_name()) {
            continue;
        }
        let key = id.as_key();
        let lease = match store.read_plugin(&id) {
            Ok(lease) => lease,
            Err(err) => {
                warn!(plugin = %key, %err, "could not inspect remote plugin installation");
                projected.retryable_failure = true;
                continue;
            }
        };
        // A missing bundle can be installed by sync after this observation.
        // Never cache an incomplete projection indefinitely.
        if !matches!(store.remote_plugin_id(&id), Ok(Some(remote_id)) if remote_id == entry.id) {
            projected.retryable_failure = true;
            continue;
        }
        projected.leases.insert(key.clone(), lease);
        projected.remote_ids.insert(key.clone(), entry.id.clone());
        projected.configs.insert(key, PluginConfig {
            enabled: entry.enabled,
            mcp_servers: HashMap::new(),
        });
    }
    projected
}

async fn load_plugin(
    config_name: String,
    plugin: &PluginConfig,
    store: &PluginStore,
    expected_source: Option<Result<String, String>>,
    verified: Option<crate::store::PluginReadLease>,
) -> (LoadedPlugin<McpServerConfig>, bool) {
    let plugin_id = PluginId::parse(&config_name);
    let local_collision = verified.is_none() && remote_plugin_key(&config_name);
    let installation_retryable = plugin_id.is_ok();
    let installation = if let Some(lease) = verified {
        Ok(lease)
    } else if let Ok(plugin_id) = &plugin_id {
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
        root,
        installation_id: installation.as_ref().ok().and_then(|installation| installation.installation_id.clone()),
        enabled: plugin.enabled,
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

    // Keep this shared lease through manifest, MCP, app and hook parsing.
    // Publishers fail busy rather than replacing files midway through a read.
    let installation = match installation {
        Ok(installation) => installation,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return (loaded_plugin, installation_retryable);
        }
    };
    if local_collision && let Ok(id) = &plugin_id {
        // A shared cache name is not an admission credential. Require local
        // provenance under this lease, never a remote or unidentified bundle.
        if !installation.has_local_source() || !matches!(store.remote_plugin_id(id), Ok(None)) {
            loaded_plugin.error = Some("no verified local plugin installation".to_string());
            return (loaded_plugin, false);
        }
    }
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

    let root_for_manifest = plugin_root.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        if !root_for_manifest.as_path().is_dir() {
            return Err("path does not exist or is not a directory".to_string());
        }
        let manifest = load_plugin_manifest(root_for_manifest.as_path())
            .ok_or_else(|| "missing or invalid plugin.json".to_string())?;
        Ok(manifest)
    })
    .await
    .unwrap_or_else(|err| Err(format!("failed to read plugin manifest: {err}")));
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return (loaded_plugin, true);
        }
    };

    let manifest_paths = &manifest.paths;
    loaded_plugin.plugin_namespace = Some(manifest.name.clone());
    let hooks = async {
        let plugin_root = plugin_root.clone();
        let plugin_id = loaded_plugin_id.clone();
        let plugin_data_root = store.plugin_data_root(&plugin_id);
        let manifest_paths = manifest_paths.clone();
        tokio::task::spawn_blocking(move || {
            discover_plugin_hooks(&plugin_root, &plugin_id, &plugin_data_root, &manifest_paths)
        })
        .await
    };
    loaded_plugin.manifest_name = Some(manifest.display_name().to_string());
    loaded_plugin.manifest_description = manifest.description.clone();
    let mcp = async {
        discover_plugin_mcp_servers_from_manifest(
            plugin_root.as_path(),
            manifest_paths,
            Some(&plugin.mcp_servers),
        )
        .await
    };
    let (mcp_servers, apps, hooks) = tokio::join!(
        mcp,
        discover_plugin_apps_from_manifest(plugin_root.as_path(), manifest_paths),
        hooks,
    );
    loaded_plugin.mcp_servers = mcp_servers.mcp_servers;
    loaded_plugin.apps = apps.apps;
    let mut retryable_failure = mcp_servers.retryable_failure || apps.retryable_failure;
    loaded_plugin.load_warnings.extend(mcp_servers.warnings);
    loaded_plugin.load_warnings.extend(apps.warnings);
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
