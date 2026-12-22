use super::LoadedPluginsCacheEntry;
use super::PluginLoadCacheKey;
use super::PluginsConfigInput;
use super::PluginsManager;
use crate::LoadedPlugin;
use crate::PluginLoadOutcome;
use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::loader::PluginHookLoadOutcome;
use crate::loader::load_plugin_hooks_from_layer_stack;
use crate::loader::load_plugins_from_layer_stack;
use crate::loader::plugin_load_warnings;
use codex_config::ConfigLayerStack;
use codex_plugin::PluginId;
use codex_protocol::auth::AuthMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

fn plugin_publication(plugin: &LoadedPlugin) -> (String, AbsolutePathBuf, Option<String>) {
    (plugin.config_name.clone(), plugin.root.clone(), plugin.installation_id.clone())
}

fn retain_first_active_plugin_mcp_server_by_name(plugins: &mut [LoadedPlugin]) -> Vec<String> {
    let mut winning_plugins = HashMap::<String, String>::new();
    let mut warnings = Vec::new();
    for plugin in plugins {
        if !plugin.is_active() {
            continue;
        }
        let plugin_config_name = plugin.config_name.clone();
        plugin.mcp_servers.retain(|server_name, _| {
            let Some(winning_plugin) = winning_plugins.get(server_name) else {
                winning_plugins.insert(server_name.clone(), plugin_config_name.clone());
                return true;
            };
            warn!(
                target: "codex_core_plugins::manager",
                server = %server_name,
                winning_plugin = %winning_plugin,
                ignored_plugin = %plugin_config_name,
                "ignoring duplicate plugin MCP server name"
            );
            warnings.push(format!(
                "Plugin `{plugin_config_name}` cannot provide MCP server `{server_name}` because plugin `{winning_plugin}` already provides that name. Other plugin capabilities remain available."
            ));
            false
        });
    }
    warnings.sort();
    warnings
}

fn resolve_loaded_plugins_for_auth_mode(
    mut plugins: Vec<LoadedPlugin>,
    auth_mode: Option<AuthMode>,
) -> PluginLoadOutcome {
    for plugin in &mut plugins {
        let plugin_active = plugin.is_active();
        apply_app_mcp_routing_policy(
            &mut plugin.apps,
            &mut plugin.mcp_servers,
            auth_mode,
            plugin_active,
        );
    }
    let mut warnings = plugin_load_warnings(&plugins);
    warnings.extend(retain_first_active_plugin_mcp_server_by_name(&mut plugins));
    PluginLoadOutcome::from_plugins(plugins).with_load_warnings(warnings)
}

impl PluginsManager {
    pub async fn plugins_for_config(&self, config: &PluginsConfigInput) -> PluginLoadOutcome {
        self.plugins_for_config_with_force_reload(config, /*force_reload*/ false)
            .await
    }

    #[instrument(
        target = "codex_core_plugins::manager",
        name = "plugins_for_config",
        level = "info",
        skip_all,
        fields(otel.name = "plugins_for_config", force_reload)
    )]
    pub(crate) async fn plugins_for_config_with_force_reload(
        &self,
        config: &PluginsConfigInput,
        force_reload: bool,
    ) -> PluginLoadOutcome {
        let remote_global_catalog_active = self.remote_global_catalog_active();
        let cache_key = PluginLoadCacheKey::from_config(config, remote_global_catalog_active);
        let _read_leases = if !force_reload {
            self.invalidate_changed_plugin_roots(&cache_key).await
        } else { Vec::new() };
        if !force_reload && let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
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
        let _read_leases = if !force_reload {
            self.invalidate_changed_plugin_roots(&cache_key).await
        } else { Vec::new() };
        if !force_reload && let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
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
            Err(warning) => return PluginLoadOutcome::default().with_load_warnings(vec![warning]),
        };
        let plugins = loaded.plugins;
        let resolved_auth_mode = self.auth_mode();
        let outcome = resolve_loaded_plugins_for_auth_mode(plugins.clone(), resolved_auth_mode);
        self.cache_loaded_plugins_if_current(
            cache_generation,
            cache_key,
            plugins,
            (resolved_auth_mode, outcome.clone()),
            loaded.retryable_failure,
        );
        outcome
    }

    fn resolve_loaded_plugins_for_auth(&self, plugins: Vec<LoadedPlugin>) -> PluginLoadOutcome {
        resolve_loaded_plugins_for_auth_mode(plugins, self.auth_mode())
    }

    /// Load plugins for a config layer stack without touching the plugins cache.
    pub async fn plugins_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
    ) -> PluginLoadOutcome {
        let plugins = load_plugins_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            self.remote_global_catalog_active(),
        )
        .await;
        match plugins {
            Ok(loaded) => self.resolve_loaded_plugins_for_auth(loaded.plugins),
            Err(warning) => PluginLoadOutcome::default().with_load_warnings(vec![warning]),
        }
    }

    /// Resolve plugin hooks for a config layer stack without loading other plugin capabilities.
    pub async fn plugin_hooks_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
    ) -> PluginHookLoadOutcome {
        load_plugin_hooks_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            self.remote_global_catalog_active(),
        )
        .await
    }

    async fn invalidate_changed_plugin_roots(
        &self,
        key: &PluginLoadCacheKey,
    ) -> Vec<crate::store::PluginReadLease> {
        let plugin_roots = {
            let cache = self.loaded_plugins_cache.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.iter().filter(|entry| entry.key == *key)
                .flat_map(|entry| entry.plugins.iter().map(plugin_publication))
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
                let (name, root, identity) = &observation;
                let current = PluginId::parse(name)
                    .ok()
                    .and_then(|id| store.read_plugin(&id).ok().filter(|current|
                        current.root.clone().unwrap_or_else(|| store.plugin_base_root(&id)) == *root
                            && current.installation_id == *identity));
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
                .any(|plugin| stale.contains(&plugin_publication(plugin))));
            drop(cache);
            for (name, root, _) in &stale {
                self.tool_suggest_metadata_cache.invalidate_local_publication(name, root.as_path());
            }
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
            cached.resolved_outcome =
                resolve_loaded_plugins_for_auth_mode(cached.plugins.clone(), auth_mode);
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
        plugins: Vec<LoadedPlugin>,
        (resolved_auth_mode, resolved_outcome): (Option<AuthMode>, PluginLoadOutcome),
        retryable_failure: bool,
    ) {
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
                resolved_auth_mode,
                resolved_outcome,
                retry_after,
            });
        }
    }
}
