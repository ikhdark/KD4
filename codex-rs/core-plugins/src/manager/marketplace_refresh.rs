use super::ConfigLayerStackIdentity;
use super::PluginMarketplaceScope;
use super::PluginsConfigInput;
use super::PluginsManager;
use crate::loader::configured_curated_plugin_ids_from_codex_home;
use crate::loader::refresh_curated_plugin_cache;
use crate::loader::refresh_non_curated_plugin_cache_from_marketplaces;
use crate::loader::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use crate::marketplace::MarketplaceDiscoveryCache;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplaceListingMode;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeError;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::marketplace_upgrade::upgrade_configured_git_marketplaces;
use crate::startup_sync::sync_openai_plugins_repo;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;

static CURATED_REPO_SYNC_HOMES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

const NON_CURATED_PLUGIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
struct NonCuratedCacheRefreshRequest {
    scopes: Vec<(ConfigLayerStackIdentity, Vec<AbsolutePathBuf>)>,
}

#[derive(Default)]
pub(super) struct NonCuratedCacheRefreshState {
    requested: Option<NonCuratedCacheRefreshRequest>,
    last_refreshed: Option<(NonCuratedCacheRefreshRequest, Instant)>,
    in_flight: bool,
    on_effective_plugins_changed: Option<EffectivePluginsChangedNotifier>,
}

/// Delivers the host's effective-plugins callback from a background worker thread.
///
/// Local cache refreshes run on plain threads, while host callbacks may spawn follow-up tasks
/// such as MCP refreshes, so the callback runs inside the runtime that scheduled the work.
#[derive(Clone)]
struct EffectivePluginsChangedNotifier {
    runtime: Option<tokio::runtime::Handle>,
    callback: Arc<dyn Fn() + Send + Sync + 'static>,
}

impl EffectivePluginsChangedNotifier {
    fn capture(callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>) -> Option<Self> {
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
    /// the host derives config, skills, and running MCP servers from those roots.
    fn publish_installed_plugin_cache_refresh(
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

    pub fn maybe_start_non_curated_plugin_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        roots: &[AbsolutePathBuf],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_non_curated_plugin_cache_refresh(
            &[PluginMarketplaceScope { config: config.clone(), roots: roots.to_vec() }],
            on_effective_plugins_changed,
        );
    }

    pub fn maybe_start_non_curated_plugin_cache_refresh_for_scopes(
        self: &Arc<Self>,
        scopes: &[PluginMarketplaceScope],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_non_curated_plugin_cache_refresh(
            scopes, on_effective_plugins_changed,
        );
    }

    fn schedule_non_curated_plugin_cache_refresh(
        self: &Arc<Self>,
        scopes: &[PluginMarketplaceScope],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        let scopes = scopes.iter()
            .map(|scope| {
                let mut roots = scope.roots.clone();
                roots.sort_unstable();
                roots.dedup();
                (ConfigLayerStackIdentity(Arc::clone(&scope.config.config_layer_stack)), roots)
            }).collect::<Vec<_>>();
        if scopes.is_empty() { return; }
        let request = NonCuratedCacheRefreshRequest { scopes };
        let on_effective_plugins_changed =
            EffectivePluginsChangedNotifier::capture(on_effective_plugins_changed);

        let should_spawn = {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            // Coalesce list requests without indefinitely treating a path or
            // floating source ref as unchanged.
            let deduped = state.requested.as_ref() == Some(&request)
                || (!state.in_flight && state.last_refreshed.as_ref().is_some_and(|(last, at)|
                    *last == request && at.elapsed() < NON_CURATED_PLUGIN_REFRESH_INTERVAL));
            // A pending pass reports to the latest host callback. The worker drops it on exit,
            // because the callback may own the thread manager that owns this manager.
            if on_effective_plugins_changed.is_some() && (state.in_flight || !deduped) {
                state.on_effective_plugins_changed = on_effective_plugins_changed;
            }
            if deduped {
                return;
            }
            state.requested = Some(request);
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-non-curated-cache-refresh".to_string())
            .spawn(move || manager.run_non_curated_plugin_cache_refresh_loop())
        {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            state.in_flight = false;
            state.requested = None;
            state.on_effective_plugins_changed = None;
            warn!(
                target: "codex_core_plugins::manager",
                "failed to start non-curated plugin cache refresh task: {err}"
            );
        }
    }

    fn start_curated_repo_sync(
        self: &Arc<Self>,
        http_client_factory: HttpClientFactory,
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
                        let configured_curated_plugin_ids =
                            configured_curated_plugin_ids_from_codex_home(codex_home.as_path());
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

    fn run_non_curated_plugin_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let state = match self.non_curated_cache_refresh_state.read() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.requested.clone()
            };

            let Some(request) = request else {
                let mut state = match self.non_curated_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.in_flight = false;
                state.on_effective_plugins_changed = None;
                return;
            };

            let refresh_result = (|| {
                let scopes = request.scopes.iter().map(|(stack, roots)| PluginMarketplaceScope {
                    config: PluginsConfigInput::new(Arc::clone(&stack.0), String::new()),
                    roots: roots.clone(),
                }).collect::<Vec<_>>();
                // Cache refresh trusts already-admitted plugins, unlike catalog
                // display's product filter. Merge raw source declarations in the
                // same scope order without routing through display metadata.
                let mut outcome = MarketplaceListOutcome::default();
                let mut seen = HashSet::new();
                let mut discovery_cache = MarketplaceDiscoveryCache::for_scope_count(scopes.len());
                for scope in &scopes {
                    let discovered = Self::list_marketplaces_with_policy(
                        self.codex_home.as_path(),
                        &scope.config,
                        &scope.roots,
                        /*curated_marketplace_path*/ None,
                        /*observations*/ None,
                        MarketplaceListingMode::Full,
                        &mut discovery_cache,
                    );
                    outcome.errors.extend(discovered.errors);
                    for mut marketplace in discovered.marketplaces {
                        marketplace.plugins.retain(|plugin| seen.insert(
                            format!("{}@{}", plugin.name, marketplace.name),
                        ));
                        outcome.marketplaces.push(marketplace);
                    }
                }
                let mut keys = scopes.iter().flat_map(|scope| configured_plugins_from_stack(
                    &scope.config.config_layer_stack, self.codex_home.as_path(),
                ).into_keys()).collect::<Vec<_>>();
                keys.sort_unstable();
                keys.dedup();
                let refreshed = refresh_non_curated_plugin_cache_from_marketplaces(
                    self.codex_home.as_path(),
                    &keys,
                    outcome,
                )?;
                Ok::<_, String>(refreshed)
            })();
            let refreshed = match refresh_result {
                Ok(refresh_outcome) => {
                    if refresh_outcome.cache_refreshed {
                        // Read the callback now: a request that joined this pass may have
                        // supplied it after the pass started.
                        let on_effective_plugins_changed =
                            match self.non_curated_cache_refresh_state.read() {
                                Ok(state) => state.on_effective_plugins_changed.clone(),
                                Err(err) => err.into_inner().on_effective_plugins_changed.clone(),
                            };
                        self.publish_installed_plugin_cache_refresh(
                            on_effective_plugins_changed.as_ref(),
                        );
                    }
                    for error in &refresh_outcome.errors {
                        warn!(
                            target: "codex_core_plugins::manager",
                            marketplace = error.marketplace_name,
                            error = %error.message,
                            "failed to refresh configured plugin cache"
                        );
                    }
                    refresh_outcome.errors.is_empty()
                }
                Err(err) => {
                    self.clear_loaded_plugins_cache();
                    warn!(
                        target: "codex_core_plugins::manager",
                        "failed to refresh non-curated plugin cache: {err}"
                    );
                    false
                }
            };

            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if refreshed {
                state.last_refreshed = Some((request.clone(), Instant::now()));
            }
            if state.requested.as_ref() == Some(&request) {
                state.requested = None;
                state.in_flight = false;
                state.on_effective_plugins_changed = None;
                return;
            }
        }
    }
}
