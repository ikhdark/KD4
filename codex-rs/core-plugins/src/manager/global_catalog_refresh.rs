//! Owns the background refresh of the cached global remote catalog.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_login::CodexAuth;
use tracing::warn;

use crate::manager::PluginsConfigInput;
use crate::manager::PluginsManager;
use crate::manager::remote_plugin_service_config;
use crate::manager::remote_refresh::RemoteRefreshAuthority;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;

struct GlobalRemoteCatalogCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
}

#[derive(Default)]
pub(in crate::manager) struct GlobalRemoteCatalogCacheRefreshState {
    requested: Option<GlobalRemoteCatalogCacheRefreshRequest>,
    active: Option<RemoteRefreshAuthority>,
    in_flight: bool,
}

impl PluginsManager {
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

    pub(in crate::manager) fn maybe_start_global_remote_catalog_cache_refresh(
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
