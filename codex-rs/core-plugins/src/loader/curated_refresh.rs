//! Owns refreshing installed plugins from the curated checkout.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use codex_config::ConfigLayerStack;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;

use crate::is_openai_curated_marketplace_name;
use crate::loader::tree_comparison::installed_tree_matches;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::load_marketplace_with_declared_names;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::startup_sync::curated_plugins_api_marketplace_path;
use crate::startup_sync::curated_plugins_marketplace_path;
use crate::store::PluginStore;
use crate::store::PluginStoreError;

/// An error about one plugin does not keep the others from being refreshed.
pub(crate) struct CuratedCacheRefreshOutcome {
    pub(crate) cache_refreshed: bool,
    pub(crate) errors: Vec<String>,
}

pub(crate) fn refresh_curated_plugin_cache(
    codex_home: &Path,
    configured_curated_plugin_ids: &[PluginId],
) -> Result<CuratedCacheRefreshOutcome, String> {
    // A different sync may have published since the caller's sync returned.
    // Re-read the version under the same authority as manifests and source copy.
    let _snapshot = crate::startup_sync::lock_curated_plugins_startup_sync(codex_home)?;
    let plugin_version = crate::startup_sync::read_curated_plugins_sha(codex_home)
        .ok_or_else(|| crate::startup_sync::CURATED_SHA_UNAVAILABLE.to_string())?;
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

    let mut outcome = CuratedCacheRefreshOutcome { cache_refreshed: false, errors: Vec::new() };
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
                match store.uninstall(plugin_id) {
                    Ok(()) => outcome.cache_refreshed = true,
                    Err(err) => outcome.errors.push(format!(
                        "failed to remove stale curated plugin cache for {plugin_key}: {err}"
                    )),
                }
            }
            continue;
        }

        let Some(source_path) = plugin_sources.get(&plugin_key).cloned() else {
            continue;
        };

        // The read lease ends here: the installation below needs the entry for itself.
        let current = match store.read_plugin(plugin_id) {
            Ok(installed) => Ok(installed.root.as_ref().is_some_and(|root| {
                root == &store.plugin_root(plugin_id, &cache_plugin_version)
                    || installed_tree_matches(source_path.as_path(), root.as_path(), None)
            })),
            Err(PluginStoreError::Uncommitted) => Ok(false),
            Err(err) => Err(err),
        };
        let refreshed = match current {
            Ok(true) => continue,
            Ok(false) => store
                .install_with_version(source_path, plugin_id.clone(), cache_plugin_version.clone()),
            Err(err) => Err(err),
        };
        match refreshed {
            Ok(_) => outcome.cache_refreshed = true,
            Err(err) => outcome.errors.push(format!(
                "failed to refresh curated plugin cache for {plugin_key}: {err}"
            )),
        }
    }

    Ok(outcome)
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

/// The curated plugins that plugin loading would use for these layers.
pub(crate) fn configured_curated_plugin_ids(
    config_layer_stack: &ConfigLayerStack,
    codex_home: &Path,
) -> Vec<PluginId> {
    let mut plugin_ids = configured_plugins_from_stack(config_layer_stack, codex_home)
        .into_keys()
        .filter_map(|plugin_key| match PluginId::parse(&plugin_key) {
            Ok(plugin_id) => Some(plugin_id),
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin_key,
                    error = %err,
                    "ignoring invalid configured plugin key during curated sync setup"
                );
                None
            }
        })
        .filter(|plugin_id| is_openai_curated_marketplace_name(plugin_id.marketplace_name()))
        .collect::<Vec<_>>();
    plugin_ids.sort_unstable_by_key(PluginId::as_key);
    plugin_ids
}
