//! Owns the background job that refreshes installed plugins from non-curated marketplaces.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::warn;

use crate::loader::refresh_non_curated_plugin_cache_from_marketplaces;
use crate::manager::ConfigLayerStackIdentity;
use crate::manager::PluginMarketplaceScope;
use crate::manager::PluginsConfigInput;
use crate::manager::PluginsManager;
use crate::manager::marketplace_refresh::EffectivePluginsChangedNotifier;
use crate::marketplace::MarketplaceDiscoveryCache;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplaceListingMode;
use crate::marketplace_policy::configured_plugins_from_stack;

const NON_CURATED_PLUGIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
struct NonCuratedCacheRefreshRequest {
    scopes: Vec<(ConfigLayerStackIdentity, Vec<AbsolutePathBuf>)>,
}

#[derive(Default)]
pub(in crate::manager) struct NonCuratedCacheRefreshState {
    requested: Option<NonCuratedCacheRefreshRequest>,
    last_refreshed: Option<(NonCuratedCacheRefreshRequest, Instant)>,
    in_flight: bool,
    on_effective_plugins_changed: Option<EffectivePluginsChangedNotifier>,
}

impl PluginsManager {
    pub fn maybe_start_non_curated_plugin_cache_refresh_for_scopes(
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
