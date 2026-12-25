//! Owns refreshing installed plugins from the curated checkout.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use codex_config::types::PluginConfig;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;

use crate::is_openai_curated_marketplace_name;
use crate::loader::tree_comparison::installed_tree_matches;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::load_marketplace_with_declared_names;
use crate::startup_sync::curated_plugins_api_marketplace_path;
use crate::startup_sync::curated_plugins_marketplace_path;
use crate::store::PluginStore;

const CONFIG_TOML_FILE: &str = "config.toml";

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
                    target: "codex_core_plugins::loader",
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
                target: "codex_core_plugins::loader",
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
    let curated_marketplace_path = AbsolutePathBuf::try_from(curated_plugins_marketplace_path(codex_home))
    .map_err(|_| "local curated marketplace is not available".to_string())?;
    let mut paths = vec![curated_marketplace_path];

    let api_marketplace_path = curated_plugins_api_marketplace_path(codex_home);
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
                target: "codex_core_plugins::loader",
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
                target: "codex_core_plugins::loader",
                path = %config_path.display(),
                error = %err,
                "{parse_error_message}"
            );
            return HashMap::new();
        }
    };

    crate::marketplace_policy::decode_configured_plugins(&user_config).unwrap_or_else(|err| {
        warn!(target: "codex_core_plugins::loader", "invalid plugins config: {err}");
        HashMap::new()
    })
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
                    target: "codex_core_plugins::loader",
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
