use super::Arc;
use super::ClientResponsePayload;
use super::Config;
use super::ConfigManager;
use super::CoreMarketplaceRemoveRequest;
use super::JSONRPCErrorError;
use super::MarketplaceAddError;
use super::MarketplaceAddParams;
use super::MarketplaceAddRequest;
use super::MarketplaceAddResponse;
use super::MarketplaceRemoveError;
use super::MarketplaceRemoveParams;
use super::MarketplaceRemoveResponse;
use super::MarketplaceUpgradeErrorInfo;
use super::MarketplaceUpgradeParams;
use super::MarketplaceUpgradeResponse;
use super::PluginRequestProcessor;
use super::Result;
use super::ThreadManager;
use super::add_marketplace_to_codex_home;
use super::internal_error;
use super::invalid_request;
use super::load_latest_config;
use super::remove_marketplace;
use crate::connection_rpc_gate::ConnectionRpcGate;

#[derive(Clone)]
pub(crate) struct MarketplaceRequestProcessor {
    config: Arc<Config>,
    config_manager: ConfigManager,
    thread_manager: Arc<ThreadManager>,
}

impl MarketplaceRequestProcessor {
    pub(crate) fn new(
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_manager: Arc<ThreadManager>,
    ) -> Self {
        Self {
            config,
            config_manager,
            thread_manager,
        }
    }

    pub(crate) async fn marketplace_add(
        &self,
        params: MarketplaceAddParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.marketplace_add_inner(params, rpc_gate)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn marketplace_remove(
        &self,
        params: MarketplaceRemoveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.marketplace_remove_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn marketplace_upgrade(
        &self,
        params: MarketplaceUpgradeParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.marketplace_upgrade_response_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn marketplace_remove_inner(
        &self,
        params: MarketplaceRemoveParams,
    ) -> Result<MarketplaceRemoveResponse, JSONRPCErrorError> {
        // Surface config load errors as before; the removal itself rereads the
        // global (non-project) layers through the reload callback.
        load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        remove_marketplace(
            self.config.codex_home.to_path_buf(),
            self.config_manager.plugin_config_reload_global(),
            CoreMarketplaceRemoveRequest {
                marketplace_name: params.marketplace_name,
            },
        )
        .await
        .map(|outcome| {
            // Removing a marketplace changes its effective plugins too, even
            // when only the user entry (not an installed root) was removed.
            PluginRequestProcessor::invalidate_effective_plugins_and_spawn_refresh(
                Arc::clone(&self.thread_manager),
                self.config_manager.clone(),
            );
            MarketplaceRemoveResponse {
                marketplace_name: outcome.marketplace_name,
                installed_root: outcome.removed_installed_root,
            }
        })
        .map_err(|err| match err {
            MarketplaceRemoveError::InvalidRequest(message) => invalid_request(message),
            MarketplaceRemoveError::Internal(message) => internal_error(message),
        })
    }

    async fn marketplace_upgrade_response_inner(
        &self,
        params: MarketplaceUpgradeParams,
    ) -> Result<MarketplaceUpgradeResponse, JSONRPCErrorError> {
        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        let plugins_manager = self.thread_manager.plugins_manager();
        let MarketplaceUpgradeParams { marketplace_name } = params;
        let plugins_input = config.plugins_config_input();
        let reload_config = self.config_manager.plugin_config_reload_global();
        let thread_manager = Arc::clone(&self.thread_manager);
        let config_manager = self.config_manager.clone();

        let outcome = tokio::task::spawn_blocking(move || {
            let outcome = plugins_manager.upgrade_configured_marketplaces_for_config(
                &plugins_input,
                marketplace_name.as_deref(),
                &reload_config,
            )?;
            if !outcome.upgraded_roots.is_empty() {
                // The blocking upgrade owns publication too: disconnect must not
                // leave same-version installed bytes behind stale host snapshots.
                PluginRequestProcessor::invalidate_effective_plugins_and_spawn_refresh(
                    thread_manager,
                    config_manager,
                );
            }
            Ok::<_, String>(outcome)
        })
        .await
        .map_err(|err| internal_error(format!("failed to upgrade marketplaces: {err}")))?
        .map_err(invalid_request)?;

        Ok(MarketplaceUpgradeResponse {
            selected_marketplaces: outcome.selected_marketplaces,
            upgraded_roots: outcome.upgraded_roots,
            errors: outcome
                .errors
                .into_iter()
                .map(|err| MarketplaceUpgradeErrorInfo {
                    marketplace_name: err.marketplace_name,
                    message: err.message,
                })
                .collect(),
        })
    }

    async fn marketplace_add_inner(
        &self,
        params: MarketplaceAddParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<MarketplaceAddResponse>, JSONRPCErrorError> {
        let cancellation = rpc_gate.cancellation_token();
        let config = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(None),
            config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None) => config?,
        };
        let codex_home = self.config.codex_home.to_path_buf();
        let requirements = config.config_layer_stack.requirements().clone();
        let request = MarketplaceAddRequest {
            source: params.source,
            ref_name: params.ref_name,
            sparse_paths: params.sparse_paths.unwrap_or_default(),
        };
        // Close and mutation admission share the gate fence. After admission,
        // the retained serialized handler must await the blocking add and
        // publish its success before yielding the config queue to the next RPC.
        let Some(add) = rpc_gate.try_commit(|| {
            add_marketplace_to_codex_home(codex_home, requirements, request)
        }) else {
            return Ok(None);
        };
        let outcome = add.await.map_err(|err| match err {
            MarketplaceAddError::InvalidRequest(message) => invalid_request(message),
            MarketplaceAddError::Internal(message) => internal_error(message),
        })?;
        if outcome.replaced {
            // Its installed plugins were bound to the new ref.
            PluginRequestProcessor::invalidate_effective_plugins_and_spawn_refresh(
                Arc::clone(&self.thread_manager),
                self.config_manager.clone(),
            );
        } else {
            // The marketplace edit bypasses ConfigManager; publish it to the next read.
            self.config_manager.invalidate_load_cache();
        }
        Ok(Some(MarketplaceAddResponse {
            marketplace_name: outcome.marketplace_name,
            installed_root: outcome.installed_root,
            already_added: outcome.already_added,
        }))
    }
}
