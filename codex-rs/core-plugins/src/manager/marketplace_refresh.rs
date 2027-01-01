//! Owns syncing the curated checkout and upgrading marketplaces, and publishing their result.

use super::PluginsConfigInput;
use super::PluginsManager;
use crate::manager::maintenance::MaintenanceInputs;
use crate::loader::configured_curated_plugin_ids;
use crate::loader::refresh_curated_plugin_cache;
use crate::loader::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeError;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::marketplace_upgrade::upgrade_configured_git_marketplaces;
use crate::startup_sync::sync_openai_plugins_repo;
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


impl PluginsManager {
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
        self.start_plugin_maintenance(MaintenanceInputs {
            auth_manager: Arc::clone(&auth_manager),
            reload_config,
            notifier: EffectivePluginsChangedNotifier::capture(on_effective_plugins_changed.clone()),
        });        let config_for_remote_sync = config.clone();
        let manager = Arc::clone(self);
        let auth_manager_for_remote_sync = auth_manager;
        let on_effective_plugins_changed = on_effective_plugins_changed.clone();
        tokio::spawn(async move {
            let auth = auth_manager_for_remote_sync.auth().await;
            if auth.is_none() {
                manager.maybe_start_remote_installed_plugins_cache_refresh(
                    &config_for_remote_sync,
                    /*auth*/ None,
                    on_effective_plugins_changed.clone(),
                );
            }
            if let Err(error) = tokio::task::spawn_blocking(move || {
                manager.maybe_start_remote_installed_plugin_bundle_sync(
                    &config_for_remote_sync,
                    auth,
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

    pub(super) fn upgrade_configured_marketplaces(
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
                    if refresh_outcome.cache_refreshed {
                        self.publish_installed_plugin_cache_refresh(on_effective_plugins_changed);
                    }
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

    /// Synchronizes the curated checkout at most once per process and home, and
    /// updates the curated plugins installed from it. An error allows another try.
    pub(super) fn sync_curated_plugins(
        &self,
        reload_config: &ConfigLayerReload,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) -> Result<(), String> {
        // Claim the actual destination even when callers use aliases or
        // the home does not yet exist.
        let codex_home = std::fs::create_dir_all(self.codex_home.as_path())
            .and_then(|()| std::fs::canonicalize(self.codex_home.as_path()))
            .map_err(|err| format!("failed to resolve curated plugin sync home: {err}"))?;
        let homes = CURATED_REPO_SYNC_HOMES.get_or_init(Mutex::default);
        if !homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(codex_home.clone())
        {
            return Ok(());
        }
        let synced = self.sync_claimed_curated_home(
            &codex_home, reload_config, on_effective_plugins_changed,
        );
        if synced.is_err() {
            homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&codex_home);
        }
        synced
    }

    fn sync_claimed_curated_home(
        &self,
        codex_home: &std::path::Path,
        reload_config: &ConfigLayerReload,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) -> Result<(), String> {
        sync_openai_plugins_repo(codex_home)
            .map_err(|err| format!("failed to sync curated plugins repo: {err}"))?;
        // Without the layers the managed policy is unknown.
        let config_layer_stack = reload_config().map_err(|err| {
            format!("failed to reload config for the curated plugin cache refresh: {err}")
        })?;
        let configured_curated_plugin_ids =
            configured_curated_plugin_ids(&config_layer_stack, self.codex_home.as_path());
        let refreshed = refresh_curated_plugin_cache(codex_home, &configured_curated_plugin_ids)?;
        if refreshed.cache_refreshed {
            self.publish_installed_plugin_cache_refresh(on_effective_plugins_changed);
        }
        if refreshed.errors.is_empty() {
            Ok(())
        } else {
            Err(refreshed.errors.join("; "))
        }
    }
}