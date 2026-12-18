use super::PluginsConfigInput;
use super::PluginsManager;
use super::remote_plugin_service_config;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::watch;
use tracing::warn;

struct RemoteInstalledPluginsCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    // App-server attaches side effects such as skills metadata invalidation and MCP refreshes when
    // remote installed state changes.
    on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(Clone, Copy)]
pub(super) enum RemoteInstalledPluginsCacheRefreshNotify {
    IfCacheChanged,
    // Remote mutations may change local bundles or active MCP state even when the installed set is
    // unchanged. Notify after `/installed` succeeds so MCP refreshes are ordered after the remote
    // installed cache.
    AfterSuccessfulRefresh,
}

#[derive(Default)]
pub(super) struct RemoteInstalledPluginsCacheRefreshState {
    requested: Option<(RemoteInstalledPluginsCacheRefreshRequest, watch::Sender<Option<u64>>)>,
    active: Option<ActiveInstalledPluginsRefresh>,
    in_flight: bool,
}

struct ActiveInstalledPluginsRefresh {
    authority: RemoteRefreshAuthority,
    completion: watch::Sender<Option<u64>>,
    ticket: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(PartialEq, Eq)]
struct RemoteRefreshAuthority {
    base_url: String,
    auth_mode: Option<AuthMode>,
    account_id: Option<String>,
    user_id: Option<String>,
    lifecycle_id: Option<String>,
    is_workspace_account: bool,
    generation: u64,
}

impl RemoteRefreshAuthority {
    fn new(config: &RemotePluginServiceConfig, auth: Option<&CodexAuth>, generation: u64) -> Self {
        Self {
            base_url: config.chatgpt_base_url.clone(),
            auth_mode: auth.map(CodexAuth::auth_mode),
            account_id: auth.and_then(CodexAuth::get_account_id),
            user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
            lifecycle_id: auth.and_then(CodexAuth::lifecycle_id),
            is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
            generation,
        }
    }
}

struct GlobalRemoteCatalogCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
}

#[derive(Default)]
pub(super) struct GlobalRemoteCatalogCacheRefreshState {
    requested: Option<GlobalRemoteCatalogCacheRefreshRequest>,
    active: Option<RemoteRefreshAuthority>,
    in_flight: bool,
}

impl PluginsManager {
    pub(crate) async fn remote_installed_plugin_marketplaces_for_suggestions(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let plugins = self.remote_installed_plugins_for_suggestions(config, auth).await?;
        Some(crate::remote::group_remote_installed_plugins_by_marketplaces(
            &plugins,
            visible_marketplaces,
        ))
    }

    /// Cold tool suggestions need a complete installed inventory to exclude
    /// already installed plugins. Join the account's refresh rather than
    /// treating a missing observation as empty or starting a parallel GET.
    pub(super) async fn remote_installed_plugins_for_suggestions(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Option<Arc<[RemoteInstalledPlugin]>> {
        let auth = auth?;
        if auth.get_account_id().is_none_or(|id| id.is_empty()) {
            return None;
        }

        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        if let Some(plugins) = self.remote_installed_plugins_at_observation(Some(generation), None) {
            return Some(plugins);
        }

        let ticket = if let Some(mut completion) =
            self.enqueue_missing_remote_installed_plugins(config, auth, generation)
        {
            // This bounds the caller's wait, including queue time. The refresh
            // continues under its existing owner if the caller stops waiting.
            tokio::time::timeout(
                crate::remote::REMOTE_INSTALLED_PLUGIN_INVENTORY_TIMEOUT,
                completion.changed(),
            )
            .await
            .ok()?
            .ok()?;
            // Do not consume a different request's published result if this
            // observation has since been superseded within the same generation.
            Some((*completion.borrow())?)
        } else {
            // Admission found the cache filled or the generation invalidated.
            None
        };
        self.remote_installed_plugins_at_observation(Some(generation), ticket)
    }

    pub(super) fn enqueue_missing_remote_installed_plugins(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: &CodexAuth,
        generation: u64,
    ) -> Option<watch::Receiver<Option<u64>>> {
        self.enqueue_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                service_config: remote_plugin_service_config(config),
                auth: Some(auth.clone()),
                generation,
                notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                on_effective_plugins_changed: None,
            },
            /*only_if_missing*/ true,
        )
    }

    pub async fn cached_global_remote_discoverable_plugins_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Vec<crate::remote::RemoteDiscoverablePlugin> {
        let Some(auth) = auth else {
            return Vec::new();
        };
        let Some(account_id) = auth.get_account_id() else {
            return Vec::new();
        };
        if account_id.is_empty() {
            return Vec::new();
        }

        crate::remote::cached_global_remote_discoverable_plugins(
            self.codex_home.as_path(),
            &remote_plugin_service_config(config),
            auth,
        )
        .await
    }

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

    pub(super) fn maybe_start_remote_installed_plugins_cache_refresh_with_notify(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        notify: RemoteInstalledPluginsCacheRefreshNotify,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                service_config: remote_plugin_service_config(config),
                auth,
                generation: self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire),
                notify,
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
            Some(on_local_cache_changed),
            Some(on_installed_snapshot),
        );
    }

    pub(super) fn maybe_start_global_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
    ) {
        self.schedule_global_remote_catalog_cache_refresh(GlobalRemoteCatalogCacheRefreshRequest {
            service_config: remote_plugin_service_config(config),
            auth,
            generation: self.remote_installed_plugins_cache_generation.load(Ordering::Acquire),
        });
    }

    fn schedule_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        request: RemoteInstalledPluginsCacheRefreshRequest,
    ) {
        let _ = self.enqueue_remote_installed_plugins_cache_refresh(
            request, /*only_if_missing*/ false,
        );
    }

    fn enqueue_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        mut request: RemoteInstalledPluginsCacheRefreshRequest,
        only_if_missing: bool,
    ) -> Option<watch::Receiver<Option<u64>>> {
        let (should_spawn, receiver) = {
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
                return None;
            }
            // Recheck after acquiring the coordinator lock in case a complete
            // observation was published after the caller saw a miss.
            if only_if_missing && self.remote_installed_plugins_cache.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            {
                return None;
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
                return Some(active.completion.subscribe());
            }
            let completion = if let Some((existing_request, completion)) = state.requested.as_ref()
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
                completion.clone()
            } else {
                watch::channel(None).0
            };
            let receiver = completion.subscribe();
            // A different authority replaces the queued request. Dropping its
            // sender wakes the old waiters without granting access to the new one.
            state.requested = Some((request, completion));
            let should_spawn = !state.in_flight;
            state.in_flight = true;
            (should_spawn, receiver)
        };
        if should_spawn {
            let manager = Arc::clone(self);
            tokio::spawn(async move {
                manager.run_remote_installed_plugins_cache_refresh_loop().await;
            });
        }
        Some(receiver)
    }

    fn schedule_global_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        request: GlobalRemoteCatalogCacheRefreshRequest,
    ) {
        let should_spawn = {
            let mut state = match self.global_remote_catalog_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            let authority = RemoteRefreshAuthority::new(
                &request.service_config, request.auth.as_ref(), request.generation,
            );
            if state.requested.is_none() && state.active.as_ref() == Some(&authority) {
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
        tokio::spawn(async move {
            manager.run_global_remote_catalog_cache_refresh_loop().await;
        });
    }

    async fn run_remote_installed_plugins_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let (request, ticket) = {
                let mut state = self.remote_installed_plugins_cache_refresh_state.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some((mut request, completion)) = state.requested.take() else {
                    state.in_flight = false;
                    return;
                };
                let ticket = self.begin_remote_installed_plugins_fetch();
                state.active = Some(ActiveInstalledPluginsRefresh {
                    completion,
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
            // Keep the attempt joinable through publication, but hold no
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
            // Only publication returns a ticket. Closing without one wakes
            // waiters on failure, invalidation or queued-request replacement.
            if accepted_success {
                active.completion.send_replace(Some(ticket));
            }
            drop(active.completion);
            let should_notify = changed || (accepted_success
                && matches!(active.notify, RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh));
            if should_notify && let Some(callback) = active.callback {
                callback();
            }
        }
    }

    async fn run_global_remote_catalog_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let mut state = match self.global_remote_catalog_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                match state.requested.take() {
                    Some(request) => {
                        state.active = Some(RemoteRefreshAuthority::new(
                            &request.service_config, request.auth.as_ref(), request.generation,
                        ));
                        request
                    }
                    None => {
                        state.active = None;
                        state.in_flight = false;
                        return;
                    }
                }
            };

            match crate::remote::refresh_global_remote_plugin_catalog(
                self.codex_home.as_path(),
                &request.service_config,
                request.auth.as_ref(),
            )
            .await
            {
                Ok(()) => {}
                Err(
                    RemotePluginCatalogError::AuthRequired
                   ,
                ) => {}
                Err(err) => {
                    warn!(
                        target: "codex_core_plugins::manager",
                        error = %err,
                        "failed to refresh cached global remote plugin catalog"
                    );
                }
            }
        }
    }
}
