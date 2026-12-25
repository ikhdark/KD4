//! Starting curated sync and marketplace upgrades, and publishing their result.

use super::PluginsConfigInput;
use super::PluginsManager;
use crate::loader::configured_curated_plugin_ids;
use crate::loader::refresh_curated_plugin_cache;
use crate::loader::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeError;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::marketplace_upgrade::upgrade_configured_git_marketplaces;
use crate::startup_sync::sync_openai_plugins_repo;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use tracing::warn;

static CURATED_REPO_SYNC_HOMES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Delivers the host's effective-plugins callback from a background worker thread.
///
/// Local cache refreshes run on plain threads, while host callbacks may spawn follow-up tasks
/// such as MCP refreshes, so the callback runs inside the runtime that scheduled the work.
#[derive(Clone)]
pub(super) struct EffectivePluginsChangedNotifier {
    runtime: Option<tokio::runtime::Handle>,
    callback: Arc<dyn Fn() + Send + Sync + 'static>,
}

impl EffectivePluginsChangedNotifier {
    pub(super) fn capture(callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>) -> Option<Self> {
        let callback = callback?;
        Some(Self {
            runtime: tokio::runtime::Handle::try_current().ok(),
            callback,
        })
    }

    fn notify(&self) {
        let _runtime = self.runtime.as_ref().map(tokio::runtime::Handle::enter);
        (self.callback)();
    }
}

#[derive(Default)]
pub(super) struct ConfiguredMarketplaceUpgradeState {
    in_flight: bool,
}

impl PluginsManager {
    fn clear_caches_after_marketplace_source_refresh(
        &self,
        installed_plugin_cache_refreshed: bool,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) {
        if installed_plugin_cache_refreshed {
            self.publish_installed_plugin_cache_refresh(on_effective_plugins_changed);
        } else {
            self.tool_suggest_metadata_cache.clear();
        }
    }

    /// Publishes a background rewrite of installed plugin roots. Besides this manager's caches,
    /// the host derives config and running MCP servers from those roots.
    pub(super) fn publish_installed_plugin_cache_refresh(
        &self,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) {
        self.clear_loaded_plugins_cache();
        if let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
            on_effective_plugins_changed.notify();
        }
    }

    pub fn maybe_start_plugin_startup_tasks_for_config(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth_manager: Arc<AuthManager>,
        reload_config: ConfigLayerReload,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        // Before any turn loads plugins and before the startup fetch below.
        self.arm_remote_installed_plugins_seed(config, auth_manager.auth_cached().as_ref());
        let local_cache_refresh_notifier =
            EffectivePluginsChangedNotifier::capture(on_effective_plugins_changed.clone());
        if !auth_manager.has_auth() {
            self.start_curated_repo_sync(
                config.http_client_factory.clone(),
                Arc::clone(&reload_config),
                local_cache_refresh_notifier.clone(),
            );
        }
        let should_spawn_marketplace_auto_upgrade = {
            let mut state = match self.configured_marketplace_upgrade_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if should_spawn_marketplace_auto_upgrade {
            let manager = Arc::clone(self);
            let config = config.clone();
            if let Err(err) = std::thread::Builder::new()
                .name("plugins-marketplace-auto-upgrade".to_string())
                .spawn(move || {
                    let outcome = manager.upgrade_configured_marketplaces(
                        &config,
                        /*marketplace_name*/ None,
                        &reload_config,
                        local_cache_refresh_notifier.as_ref(),
                    );
                    match outcome {
                        Ok(outcome) => {
                            for error in outcome.errors {
                                warn!(
                                    target: "codex_core_plugins::manager",
                                    marketplace = error.marketplace_name,
                                    error = %error.message,
                                    "failed to auto-upgrade configured marketplace"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(
                                target: "codex_core_plugins::manager",
                                "failed to auto-upgrade configured marketplaces: {err}"
                            );
                        }
                    }

                    let mut state = match manager.configured_marketplace_upgrade_state.write() {
                        Ok(state) => state,
                        Err(err) => err.into_inner(),
                    };
                    state.in_flight = false;
                })
            {
                let mut state = match self.configured_marketplace_upgrade_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.in_flight = false;
                warn!(
                    target: "codex_core_plugins::manager",
                    "failed to start configured marketplace auto-upgrade task: {err}"
                );
            }
        }
        let config_for_remote_sync = config.clone();
        let manager = Arc::clone(self);
        let auth_manager_for_remote_sync = auth_manager;
        let on_effective_plugins_changed = on_effective_plugins_changed.clone();
        tokio::spawn(async move {
            let auth = auth_manager_for_remote_sync.auth().await;
            if auth.as_ref().is_some() {
                manager.maybe_start_recommended_plugins_refresh(&config_for_remote_sync, auth.clone());
            } else {
                manager.maybe_start_remote_plugin_caches_refresh(
                    &config_for_remote_sync,
                    auth.clone(),
                    on_effective_plugins_changed.clone(),
                );
            }
            let bundle_manager = Arc::clone(&manager);
            let bundle_config = config_for_remote_sync.clone();
            let bundle_auth = auth.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                bundle_manager.maybe_start_remote_installed_plugin_bundle_sync(
                    &bundle_config,
                    bundle_auth,
                    on_effective_plugins_changed,
                );
            })
            .await
            {
                warn!(
                    target: "codex_core_plugins::manager",
                    %error, "remote installed plugin startup worker failed"
                );
            }
            manager.maybe_start_global_remote_catalog_cache_refresh(&config_for_remote_sync, auth);
        });
    }

    pub fn upgrade_configured_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        reload_config: &ConfigLayerReload,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        self.upgrade_configured_marketplaces(
            config,
            marketplace_name,
            reload_config,
            /*on_effective_plugins_changed*/ None,
        )
    }

    fn upgrade_configured_marketplaces(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        reload_config: &ConfigLayerReload,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        let mut outcome = upgrade_configured_git_marketplaces(
            self.codex_home.as_path(),
            &config.config_layer_stack,
            marketplace_name,
            reload_config,
        );
        if let Some(marketplace_name) = marketplace_name
            && outcome.selected_marketplaces.is_empty()
        {
            return Err(format!(
                "marketplace `{marketplace_name}` is not configured as a Git marketplace"
            ));
        }
        if !outcome.upgraded_roots.is_empty() {
            let mut configured_plugin_keys = configured_plugins_from_stack(
                &config.config_layer_stack,
                self.codex_home.as_path(),
            )
            .into_keys()
            .collect::<Vec<_>>();
            configured_plugin_keys.sort_unstable();
            match refresh_non_curated_plugin_cache_if_contents_changed_detailed(
                self.codex_home.as_path(),
                &outcome.upgraded_roots,
                &configured_plugin_keys,
            ) {
                Ok(refresh_outcome) => {
                    self.clear_caches_after_marketplace_source_refresh(
                        refresh_outcome.cache_refreshed,
                        on_effective_plugins_changed,
                    );
                    outcome
                        .errors
                        .extend(refresh_outcome.errors.into_iter().map(|error| {
                            ConfiguredMarketplaceUpgradeError {
                                marketplace_name: error.marketplace_name,
                                message: error.message,
                            }
                        }));
                }
                Err(err) => {
                    self.clear_loaded_plugins_cache();
                    outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                        marketplace_name: marketplace_name
                            .unwrap_or("all configured marketplaces")
                            .to_string(),
                        message: format!(
                            "failed to refresh installed plugin cache after marketplace upgrade: {err}"
                        ),
                    });
                }
            }
        }
        Ok(outcome)
    }

    fn start_curated_repo_sync(
        self: &Arc<Self>,
        http_client_factory: HttpClientFactory,
        reload_config: ConfigLayerReload,
        on_effective_plugins_changed: Option<EffectivePluginsChangedNotifier>,
    ) {
        let manager = Arc::clone(self);
        let codex_home = self.codex_home.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-curated-repo-sync".to_string())
            .spawn(move || {
                // Claim the actual destination even when callers use aliases or
                // the home does not yet exist. Do this off the startup caller.
                let codex_home = match std::fs::create_dir_all(codex_home.as_path())
                    .and_then(|()| std::fs::canonicalize(codex_home.as_path()))
                {
                    Ok(path) => path,
                    Err(err) => {
                        warn!(
                            target: "codex_core_plugins::manager",
                            "failed to resolve curated plugin sync home: {err}"
                        );
                        return;
                    }
                };
                let homes = CURATED_REPO_SYNC_HOMES.get_or_init(Mutex::default);
                if !homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(codex_home.clone())
                {
                    return;
                }
                let release_failed_sync = || {
                    homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&codex_home);
                };
                match sync_openai_plugins_repo(codex_home.as_path(), http_client_factory) {
                    Ok(curated_plugin_version) => {
                        let config_layer_stack = match reload_config() {
                            Ok(config_layer_stack) => config_layer_stack,
                            Err(err) => {
                                // Without the layers the managed policy is unknown.
                                manager.clear_caches_after_marketplace_source_refresh(
                                    /*installed_plugin_cache_refreshed*/ false,
                                    on_effective_plugins_changed.as_ref(),
                                );
                                release_failed_sync();
                                warn!(
                                    target: "codex_core_plugins::manager",
                                    "failed to reload config for the curated plugin cache refresh: {err}"
                                );
                                return;
                            }
                        };
                        let configured_curated_plugin_ids = configured_curated_plugin_ids(
                            &config_layer_stack,
                            manager.codex_home.as_path(),
                        );
                        match refresh_curated_plugin_cache(
                            codex_home.as_path(),
                            &curated_plugin_version,
                            &configured_curated_plugin_ids,
                        ) {
                            Ok(cache_refreshed) => {
                                manager.clear_caches_after_marketplace_source_refresh(
                                    cache_refreshed,
                                    on_effective_plugins_changed.as_ref(),
                                );
                            }
                            Err(err) => {
                                // Earlier plugins in this pass may already have been reinstalled.
                                manager.publish_installed_plugin_cache_refresh(
                                    on_effective_plugins_changed.as_ref(),
                                );
                                release_failed_sync();
                                warn!(
                                    target: "codex_core_plugins::manager",
                                    "failed to refresh curated plugin cache after sync: {err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        release_failed_sync();
                        warn!(
                            target: "codex_core_plugins::manager",
                            "failed to sync curated plugins repo: {err}"
                        );
                    }
                }
            })
        {
            warn!(
                target: "codex_core_plugins::manager",
                "failed to start curated plugins repo sync task: {err}"
            );
        }
    }

}
