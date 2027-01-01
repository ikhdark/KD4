//! Loads plugins and revalidates the publications behind cached outcomes.

use super::PluginsConfigInput;
use super::PluginsManager;
use crate::LoadedPlugin;
use crate::PluginLoadOutcome;
use crate::app_mcp_routing::apps_route_available;
use crate::loader::load_plugins_from_layer_stack;
use crate::loader::plugin_load_warnings;
use codex_plugin::PluginId;
use codex_protocol::auth::AuthMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;
use codex_config::ConfigLayerStack;
use codex_config::types::McpServerConfig;

const REMOTE_DISCOVERY_INCOMPLETE: &str =
    "Remote plugin discovery is incomplete; some remotely installed plugins may be missing.";

fn plugin_publication(
    entry: &LoadedPluginsCacheEntry,
    plugin: &LoadedPlugin,
) -> (String, AbsolutePathBuf, Option<String>, Option<String>) {
    (
        plugin.config_name.clone(),
        plugin.root.clone(),
        plugin.installation_id.clone(),
        entry.remote_ids.get(&plugin.config_name).cloned(),
    )
}

/// The first active plugin keeps a server name. A later plugin with another server of
/// that name provides it as `<plugin>_<server>`; the same server is not started twice.
/// The user's settings were applied under the original name before.
fn separate_plugin_mcp_servers_by_name(plugins: &mut [LoadedPlugin]) -> Vec<String> {
    let mut taken = plugins
        .iter()
        .filter(|plugin| plugin.is_active())
        .flat_map(|plugin| plugin.mcp_servers.keys().cloned())
        .collect::<HashSet<_>>();
    let mut winners = HashMap::<String, (String, McpServerConfig)>::new();
    let mut warnings = Vec::new();
    for plugin in plugins.iter_mut().filter(|plugin| plugin.is_active()) {
        let plugin_name = plugin.config_name.split('@').next().unwrap_or_default().to_owned();
        let mut servers = std::mem::take(&mut plugin.mcp_servers).into_iter().collect::<Vec<_>>();
        servers.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (server_name, config) in servers {
            let Some((winning_plugin, winning_config)) = winners.get(&server_name) else {
                winners.insert(server_name.clone(), (plugin.config_name.clone(), config.clone()));
                plugin.mcp_servers.insert(server_name, config);
                continue;
            };
            if *winning_config == config {
                continue;
            }
            let own_name = format!("{plugin_name}_{server_name}");
            if taken.insert(own_name.clone()) {
                plugin.mcp_servers.insert(own_name, config);
                continue;
            }
            warnings.push(format!(
                "Plugin `{}` cannot provide MCP server `{server_name}` because plugin `{winning_plugin}` already provides that name. Other plugin capabilities remain available.",
                plugin.config_name
            ));
        }
    }
    warnings.sort();
    warnings
}

fn resolve_loaded_plugins_for_auth_mode(
    mut plugins: Vec<LoadedPlugin>,
    auth_mode: Option<AuthMode>,
    remote_discovery_incomplete: bool,
) -> PluginLoadOutcome {
    if !apps_route_available(auth_mode) {
        for plugin in &mut plugins {
            plugin.apps.clear();
        }
    }
    let (mut capability_warnings, mut discovery_warnings) = plugin_load_warnings(&plugins);
    capability_warnings.extend(separate_plugin_mcp_servers_by_name(&mut plugins));
    if remote_discovery_incomplete {
        discovery_warnings.push(REMOTE_DISCOVERY_INCOMPLETE.to_string());
    }
    PluginLoadOutcome::from_plugins(plugins)
        .with_load_diagnostics(capability_warnings, discovery_warnings)
}

impl PluginsManager {
    #[instrument(
        target = "codex_core_plugins::manager",
        name = "plugins_for_config",
        level = "info",
        skip_all,
        fields(otel.name = "plugins_for_config")
    )]
    pub async fn plugins_for_config(&self, config: &PluginsConfigInput) -> PluginLoadOutcome {
        if !self.workspace_plugins_enabled().await {
            return PluginLoadOutcome::default();
        }
        self.load_admitted_plugins(config).await
    }

    /// Selected plugin registrations and discovered plugins share this workspace decision.
    pub async fn plugins_for_mcp(&self, config: &PluginsConfigInput) -> Option<PluginLoadOutcome> {
        if !self.workspace_plugins_enabled().await {
            return None;
        }
        Some(self.load_admitted_plugins(config).await)
    }

    async fn load_admitted_plugins(&self, config: &PluginsConfigInput) -> PluginLoadOutcome {
        let remote_global_catalog_active = self.remote_global_catalog_active();
        let cache_key = PluginLoadCacheKey::from_config(config, remote_global_catalog_active);
        let _read_leases = self.invalidate_changed_plugin_roots(&cache_key).await;
        if let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
            return outcome;
        }
        drop(_read_leases);

        let load = self.plugin_load_for_key(&cache_key);
        let Ok(_key_permit) = load.acquire().await else {
            return PluginLoadOutcome::default();
        };
        let Ok(_load_permit) = self.loaded_plugins_load_semaphore.acquire().await else {
            warn!(target: "codex_core_plugins::manager", "plugin load semaphore closed");
            return PluginLoadOutcome::default();
        };
        let _read_leases = self.invalidate_changed_plugin_roots(&cache_key).await;
        if let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
            return outcome;
        }
        drop(_read_leases);
        let cache_generation = self.loaded_plugins_cache_generation();
        let plugins = load_plugins_from_layer_stack(
            &config.config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            remote_global_catalog_active,
        )
        .await;
        let loaded = match plugins {
            Ok(loaded) => loaded,
            Err(warning) => {
                return PluginLoadOutcome::default().with_load_diagnostics(Vec::new(), vec![warning]);
            }
        };
        self.maintenance.report_missing(config, loaded.missing.clone());
        let resolved_auth_mode = self.auth_mode();
        let outcome = resolve_loaded_plugins_for_auth_mode(
            loaded.plugins.clone(),
            resolved_auth_mode,
            loaded.remote_discovery_incomplete,
        );
        self.cache_loaded_plugins_if_current(
            cache_generation,
            cache_key,
            loaded,
            (resolved_auth_mode, outcome.clone()),
        );
        outcome
    }

    async fn invalidate_changed_plugin_roots(
        &self,
        key: &PluginLoadCacheKey,
    ) -> Vec<crate::store::PluginReadLease> {
        let plugin_roots = {
            let cache = self.loaded_plugins_cache.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.iter().filter(|entry| entry.key == *key)
                .flat_map(|entry| entry.plugins.iter().map(move |plugin| plugin_publication(entry, plugin)))
                .collect::<HashSet<_>>()
        };
        if plugin_roots.is_empty() {
            return Vec::new();
        }
        // Reobserve every publication, holding successful read leases through
        // the cache lookup. Distinct observations of the same plugin can disagree.
        let store = self.store.clone();
        let observations = plugin_roots.clone();
        let (leases, stale) = tokio::task::spawn_blocking(move || {
            let mut leases = Vec::new();
            let mut stale = HashSet::new();
            for observation in observations {
                let (name, root, identity, remote_id) = &observation;
                let current = PluginId::parse(name)
                    .ok()
                    .and_then(|id| store.read_plugin(&id).ok().filter(|current|
                        current.root.clone().unwrap_or_else(|| store.plugin_base_root(&id)) == *root
                            && current.installation_id == *identity
                            && remote_id.as_ref().is_none_or(|expected| {
                                matches!(current.remote_plugin_id(), Ok(Some(id)) if id == *expected)
                            })));
                if let Some(current) = current {
                    leases.push(current);
                } else {
                    stale.insert(observation);
                }
            }
            (leases, stale)
        }).await.unwrap_or_else(|_| (Vec::new(), plugin_roots));
        if !stale.is_empty() {
            let mut cache = self.loaded_plugins_cache.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Fence in-flight loads that may have read the retired publication.
            cache.generation = cache.generation.wrapping_add(1);
            cache.entries.retain(|entry| !entry.plugins.iter()
                .any(|plugin| stale.contains(&plugin_publication(entry, plugin))));
        }
        leases
    }

    fn cached_plugin_outcome(&self, key: &PluginLoadCacheKey) -> Option<PluginLoadOutcome> {
        let auth_mode = self.auth_mode();
        {
            let cache = self
                .loaded_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cached = cache.entries.iter().find(|cached| cached.key == *key
                && cached.retry_after.is_none_or(|deadline| std::time::Instant::now() < deadline))?;
            if cached.resolved_auth_mode == auth_mode {
                return Some(cached.resolved_outcome.clone());
            }
        }
        let mut cache = self
            .loaded_plugins_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = cache.entries.iter_mut().find(|cached| cached.key == *key
            && cached.retry_after.is_none_or(|deadline| std::time::Instant::now() < deadline))?;
        if cached.resolved_auth_mode != auth_mode {
            cached.resolved_outcome = resolve_loaded_plugins_for_auth_mode(
                cached.plugins.clone(),
                auth_mode,
                cached.remote_discovery_incomplete,
            );
            cached.resolved_auth_mode = auth_mode;
        }
        Some(cached.resolved_outcome.clone())
    }

    fn plugin_load_for_key(&self, key: &PluginLoadCacheKey) -> Arc<tokio::sync::Semaphore> {
        let mut loads = self.plugin_loads_by_key.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loads.retain(|(_, load)| load.strong_count() != 0);
        if let Some(load) = loads.iter().find_map(|(current, load)| {
            (current == key).then(|| load.upgrade()).flatten()
        }) {
            return load;
        }
        let load = Arc::new(tokio::sync::Semaphore::new(1));
        loads.push((key.clone(), Arc::downgrade(&load)));
        load
    }

    fn loaded_plugins_cache_generation(&self) -> u64 {
        match self.loaded_plugins_cache.read() {
            Ok(cache) => cache.generation,
            Err(err) => err.into_inner().generation,
        }
    }

    fn cache_loaded_plugins_if_current(
        &self,
        generation: u64,
        key: PluginLoadCacheKey,
        loaded: crate::loader::LoadedPlugins,
        (resolved_auth_mode, resolved_outcome): (Option<AuthMode>, PluginLoadOutcome),
    ) {
        let crate::loader::LoadedPlugins {
            plugins,
            remote_ids,
            remote_discovery_incomplete,
            retryable_failure,
            missing: _,
        } = loaded;
        let mut cache = match self.loaded_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation == generation {
            let retry_after = (retryable_failure
                || plugins.iter().any(|plugin| plugin.error.is_some()))
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(30));
            cache.entries.retain(|cached| cached.key != key);
            if cache.entries.len() >= 4 {
                cache.entries.remove(0);
            }
            cache.entries.push(LoadedPluginsCacheEntry {
                key,
                plugins,
                remote_ids,
                remote_discovery_incomplete,
                resolved_auth_mode,
                resolved_outcome,
                retry_after,
            });
        }
    }
}

pub(super) struct LoadedPluginsCacheEntry {
    key: PluginLoadCacheKey,
    plugins: Vec<LoadedPlugin>,
    remote_ids: HashMap<String, String>,
    remote_discovery_incomplete: bool,
    resolved_auth_mode: Option<AuthMode>,
    resolved_outcome: PluginLoadOutcome,
    retry_after: Option<std::time::Instant>,
}

#[derive(Default)]
pub(super) struct LoadedPluginsCache {
    generation: u64,
    entries: Vec<LoadedPluginsCacheEntry>,
}

#[derive(Clone, Debug)]
pub(super) struct ConfigLayerStackIdentity(pub(super) Arc<ConfigLayerStack>);

impl PartialEq for ConfigLayerStackIdentity {
    fn eq(&self, other: &Self) -> bool {
        // Independent config loads can describe the exact same layers.
        // Keep origins, requirements, and discovery context in the comparison.
        Arc::ptr_eq(&self.0, &other.0) || self.0.as_ref() == other.0.as_ref()
    }
}

impl Eq for ConfigLayerStackIdentity {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PluginLoadCacheKey {
    config_layer_stack: ConfigLayerStackIdentity,
    remote_global_catalog_active: bool,
}

impl PluginLoadCacheKey {
    pub(super) fn from_config(config: &PluginsConfigInput, remote_global_catalog_active: bool) -> Self {
        Self {
            config_layer_stack: ConfigLayerStackIdentity(Arc::clone(&config.config_layer_stack)),
            remote_global_catalog_active,
        }
    }
}

impl PluginsManager {
    pub(super) fn clear_loaded_plugins_cache(&self) {
        let mut cache = match self.loaded_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.clear();
    }
}
