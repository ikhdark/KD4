//! The refresh queue for the account's installed remote plugins.

use super::PluginsConfigInput;
use super::PluginsManager;
use super::remote_plugin_service_config;
use crate::chatgpt_account_scope;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;
use codex_connectors::account_snapshot::ChatgptAccountScope;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tracing::warn;

const SYNC_RETRY_PAUSES: [Duration; 3] =
    [Duration::from_secs(30), Duration::from_secs(2 * 60), Duration::from_secs(10 * 60)];

struct RemoteInstalledPluginsCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    // App-server attaches side effects such as plugin metadata invalidation and MCP refreshes when
    // remote installed state changes.
    on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(Clone, Copy)]
enum RemoteInstalledPluginsCacheRefreshNotify {
    IfCacheChanged,
    // Remote mutations may change local bundles or active MCP state even when the installed set is
    // unchanged. Notify after `/installed` succeeds so MCP refreshes are ordered after the remote
    // installed cache.
    AfterSuccessfulRefresh,
}

#[derive(Default)]
pub(super) struct RemoteInstalledPluginsCacheRefreshState {
    requested: Option<RemoteInstalledPluginsCacheRefreshRequest>,
    active: Option<ActiveInstalledPluginsRefresh>,
    in_flight: bool,
}

struct ActiveInstalledPluginsRefresh {
    authority: RemoteRefreshAuthority,
    ticket: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(PartialEq, Eq)]
struct RemoteRefreshAuthority {
    scope: ChatgptAccountScope,
    auth_mode: Option<AuthMode>,
    lifecycle_id: Option<String>,
    generation: u64,
}

impl RemoteRefreshAuthority {
    fn new(config: &RemotePluginServiceConfig, auth: Option<&CodexAuth>, generation: u64) -> Self {
        Self {
            scope: chatgpt_account_scope(&config.chatgpt_base_url, auth),
            auth_mode: auth.map(CodexAuth::auth_mode),
            lifecycle_id: auth.and_then(CodexAuth::lifecycle_id),
            generation,
        }
    }
}

impl PluginsManager {
    pub fn maybe_start_remote_installed_plugins_cache_refresh_after_mutation(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        if self.fence_remote_installed_plugins_fetches(generation) {
            self.schedule_remote_installed_plugins_cache_refresh(
                RemoteInstalledPluginsCacheRefreshRequest {
                    service_config: remote_plugin_service_config(config),
                    auth,
                    generation,
                    notify: RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh,
                    on_effective_plugins_changed,
                },
            );
        }
    }

    pub fn maybe_start_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                service_config: remote_plugin_service_config(config),
                auth,
                generation: self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire),
                notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                on_effective_plugins_changed,
            },
        );
    }

    pub fn maybe_start_remote_installed_plugin_bundle_sync(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.start_remote_bundle_sync(config, auth, on_effective_plugins_changed, &SYNC_RETRY_PAUSES);
    }

    /// Repeats the sync for the same account after a failure that may heal, unless
    /// another sync was started in the meantime.
    fn start_remote_bundle_sync(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
        retry_pauses: &'static [Duration],
    ) {
        let run = self.remote_bundle_sync_runs.fetch_add(1, Ordering::AcqRel) + 1;
        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        let ticket = self.begin_remote_installed_plugins_fetch();
        let service_config = remote_plugin_service_config(config);
        let on_local_cache_changed = {
            let manager = Arc::clone(self);
            let callback = on_effective_plugins_changed.clone();
            Arc::new(move || {
                // A newly installed bundle need not have a previously cached
                // root to revalidate. Invalidate even without a network result.
                let cache = manager.remote_installed_plugins_cache.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if manager.remote_installed_plugins_cache_generation.load(Ordering::Acquire)
                    != generation
                {
                    return;
                }
                manager.clear_loaded_plugins_cache();
                drop(cache);
                if let Some(callback) = &callback {
                    callback();
                }
            })
        };
        let on_incomplete = retry_pauses.split_first().map(|(pause, later_pauses)| {
            let manager = Arc::downgrade(self);
            let config = config.clone();
            let auth = auth.clone();
            let callback = on_effective_plugins_changed.clone();
            Arc::new(move || {
                let (manager, config) = (manager.clone(), config.clone());
                let (auth, callback) = (auth.clone(), callback.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(*pause).await;
                    if let Some(manager) = manager.upgrade()
                        && manager.remote_bundle_sync_runs.load(Ordering::Acquire) == run
                        && manager.remote_installed_plugins_cache_generation.load(Ordering::Acquire) == generation
                    {
                        manager.start_remote_bundle_sync(&config, auth, callback, later_pauses);
                    }
                });
            }) as Arc<dyn Fn() + Send + Sync>
        });
        let on_installed_snapshot = {
            let manager = Arc::clone(self);
            let service_config = service_config.clone();
            let auth = auth.clone();
            Arc::new(move |snapshot: Option<Vec<RemoteInstalledPlugin>>| {
                if let Some(plugins) = snapshot {
                    if let Some(true) = manager.accept_remote_installed_plugins(
                        &service_config, auth.as_ref(), plugins, generation, ticket,
                    ) && let Some(callback) = &on_effective_plugins_changed
                    {
                        callback();
                    }
                } else {
                    // Signed URLs can fail independently of ordinary inventory.
                    // Fetch that representation only on the failure path; a
                    // partial signed response cannot replace accepted state.
                    manager.schedule_remote_installed_plugins_cache_refresh(
                        RemoteInstalledPluginsCacheRefreshRequest {
                            service_config: service_config.clone(),
                            auth: auth.clone(),
                            generation,
                            notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                            on_effective_plugins_changed: on_effective_plugins_changed.clone(),
                        },
                    );
                }
            })
        };

        crate::remote::maybe_start_remote_installed_plugin_bundle_sync(
            self.codex_home.clone(),
            service_config,
            auth,
            crate::remote::SyncListeners {
                on_local_cache_changed: Some(on_local_cache_changed),
                on_incomplete,
                on_installed_snapshot: Some(on_installed_snapshot),
            },
        );
    }

    fn schedule_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        mut request: RemoteInstalledPluginsCacheRefreshRequest,
    ) {
        let should_spawn = {
            let mut state = match self.remote_installed_plugins_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            // A delayed old-account callback must not replace the pending refresh
            // for the current account. The publication fence still handles an
            // invalidation racing already-admitted work.
            if request.generation
                != self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire)
            {
                return;
            }
            let authority = RemoteRefreshAuthority::new(
                &request.service_config, request.auth.as_ref(), request.generation,
            );
            // A post-mutation fence reserves a newer ticket and therefore
            // cannot be satisfied by a GET already in flight.
            if state.requested.is_none()
                && let Some(active) = state.active.as_mut()
                && active.authority == authority
                && active.ticket >= self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire)
            {
                if request.on_effective_plugins_changed.is_some() {
                    active.callback = request.on_effective_plugins_changed;
                }
                if matches!(request.notify, RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh) {
                    active.notify = request.notify;
                }
                return;
            }
            if let Some(existing_request) = state.requested.as_ref()
                && RemoteRefreshAuthority::new(
                    &existing_request.service_config, existing_request.auth.as_ref(), existing_request.generation,
                ) == authority
            {
                if matches!(
                    existing_request.notify,
                    RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh
                ) {
                    request.notify =
                        RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh;
                }
                if request.on_effective_plugins_changed.is_none() {
                    request.on_effective_plugins_changed =
                        existing_request.on_effective_plugins_changed.clone();
                }
            }
            // A different authority replaces the queued request.
            state.requested = Some(request);
            let should_spawn = !state.in_flight;
            state.in_flight = true;
            should_spawn
        };
        if should_spawn {
            let manager = Arc::clone(self);
            tokio::spawn(async move {
                manager.run_remote_installed_plugins_cache_refresh_loop().await;
            });
        }
    }

    async fn run_remote_installed_plugins_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let (request, ticket) = {
                let mut state = self.remote_installed_plugins_cache_refresh_state.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(mut request) = state.requested.take() else {
                    state.in_flight = false;
                    return;
                };
                let ticket = self.begin_remote_installed_plugins_fetch();
                state.active = Some(ActiveInstalledPluginsRefresh {
                    authority: RemoteRefreshAuthority::new(
                        &request.service_config, request.auth.as_ref(), request.generation,
                    ),
                    ticket,
                    notify: request.notify,
                    callback: request.on_effective_plugins_changed.take(),
                });
                (request, ticket)
            };
            let installed_plugins = crate::remote::fetch_remote_installed_plugins(
                &request.service_config, request.auth.as_ref(),
            ).await;
            // Later requests may join this attempt through publication, but hold no
            // coordinator lock while updating the cache.
            let (changed, accepted_success) = match installed_plugins {
                Ok(plugins) => {
                    let accepted = self.accept_remote_installed_plugins(
                        &request.service_config, request.auth.as_ref(), plugins, request.generation, ticket,
                    );
                    (accepted.unwrap_or(false), accepted.is_some())
                }
                Err(RemotePluginCatalogError::AuthRequired) => {
                    let changed = self.clear_remote_installed_plugins_cache_if_generation(request.generation, Some(ticket))
                        .unwrap_or(false);
                    (changed, false)
                }
                Err(err) => {
                    warn!(
                        target: "codex_core_plugins::manager",
                        error = %err, "failed to refresh remote installed plugins cache"
                    );
                    (false, false)
                }
            };
            let active = self.remote_installed_plugins_cache_refresh_state.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active.take();
            let Some(active) = active else { continue; };
            let should_notify = changed || (accepted_success
                && matches!(active.notify, RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh));
            if should_notify && let Some(callback) = active.callback {
                callback();
            }
        }
    }

}
