use super::PluginRequestProcessor;
use super::hydrate_remote_plugin_local_versions;
use super::install::INVALID_REMOTE_PLUGIN_ID;
use super::plugin_share_principal_from_remote;
use super::plugin_service_config;
use super::remote_plugin_catalog_error_to_jsonrpc;
use super::remote_plugin_share_discoverability_to_info;
use super::remote_plugin_summary_to_info;
use codex_app_server_protocol_types::PluginShareTargetRole;
use codex_core_plugins::remote::is_valid_remote_plugin_id;
use codex_core_plugins::remote::share_path_mapping_failed;
use crate::error_code::invalid_request;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexAuth;
use crate::request_processors::Config;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::PluginShareCheckoutParams;
use crate::request_processors::PluginShareCheckoutResponse;
use crate::request_processors::PluginShareDeleteParams;
use crate::request_processors::PluginShareDeleteResponse;
use crate::request_processors::PluginShareDiscoverability;
use crate::request_processors::PluginShareListItem;
use crate::request_processors::PluginShareListParams;
use crate::request_processors::PluginShareListResponse;
use crate::request_processors::PluginSharePrincipalType;
use crate::request_processors::PluginShareSaveParams;
use crate::request_processors::PluginShareSaveResponse;
use crate::request_processors::PluginShareTarget;
use crate::request_processors::PluginShareUpdateDiscoverability;
use crate::request_processors::PluginShareUpdateTargetsParams;
use crate::request_processors::PluginShareUpdateTargetsResponse;
use crate::request_processors::RemoteCatalogPluginShareSummary;
use crate::request_processors::Result;
use crate::request_processors::load_latest_config;
use crate::error_code::internal_error;
use super::super::AbsolutePathBuf;
use super::super::MarketplacePluginSource;
use super::super::PluginShareContext;

fn validate_share_plugin_id(plugin_id: &str) -> Result<(), JSONRPCErrorError> {
    if !is_valid_remote_plugin_id(plugin_id) {
        return Err(invalid_request(INVALID_REMOTE_PLUGIN_ID));
    }
    Ok(())
}

fn remote_plugin_share_discoverability(
    discoverability: PluginShareDiscoverability,
) -> codex_core_plugins::remote::RemotePluginShareDiscoverability {
    match discoverability {
        PluginShareDiscoverability::Listed => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Listed
        }
        PluginShareDiscoverability::Unlisted => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Unlisted
        }
        PluginShareDiscoverability::Private => {
            codex_core_plugins::remote::RemotePluginShareDiscoverability::Private
        }
    }
}

fn remote_plugin_share_update_discoverability(
    discoverability: PluginShareUpdateDiscoverability,
) -> codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability {
    match discoverability {
        PluginShareUpdateDiscoverability::Unlisted => {
            codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability::Unlisted
        }
        PluginShareUpdateDiscoverability::Private => {
            codex_core_plugins::remote::RemotePluginShareUpdateDiscoverability::Private
        }
    }
}

fn normalize_client_plugin_share_targets(
    targets: Vec<PluginShareTarget>,
) -> Result<Vec<PluginShareTarget>, JSONRPCErrorError> {
    if targets
        .iter()
        .any(|target| target.principal_type == PluginSharePrincipalType::Workspace)
    {
        return Err(invalid_request(
            "shareTargets cannot include workspace principals; use discoverability UNLISTED for workspace link access",
        ));
    }
    let mut roles = HashMap::new();
    let mut normalized = Vec::new();
    for target in &targets {
        let key = (target.principal_type, target.principal_id.as_str());
        match roles.insert(key, target.role) {
            None => normalized.push(target.clone()),
            Some(role) if role == target.role => {}
            Some(_) => {
                return Err(invalid_request(format!(
                    "shareTargets specifies conflicting roles for {:?} principal {:?}",
                    target.principal_type, target.principal_id
                )));
            }
        }
    }
    Ok(normalized)
}

fn remote_plugin_share_target_role(
    role: PluginShareTargetRole,
) -> codex_core_plugins::remote::RemotePluginShareTargetRole {
    match role {
        PluginShareTargetRole::Reader => {
            codex_core_plugins::remote::RemotePluginShareTargetRole::Reader
        }
        PluginShareTargetRole::Editor => {
            codex_core_plugins::remote::RemotePluginShareTargetRole::Editor
        }
    }
}

fn remote_plugin_share_targets(
    targets: Vec<PluginShareTarget>,
) -> Vec<codex_core_plugins::remote::RemotePluginShareTarget> {
    targets
        .into_iter()
        .map(
            |target| codex_core_plugins::remote::RemotePluginShareTarget {
                principal_type: match target.principal_type {
                    PluginSharePrincipalType::User => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::User
                    }
                    PluginSharePrincipalType::Group => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::Group
                    }
                    PluginSharePrincipalType::Workspace => {
                        codex_core_plugins::remote::RemotePluginSharePrincipalType::Workspace
                    }
                },
                principal_id: target.principal_id,
                role: remote_plugin_share_target_role(target.role),
            },
        )
        .collect()
}

impl PluginRequestProcessor {
    pub(crate) async fn plugin_share_save(
        &self,
        params: PluginShareSaveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_save_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_update_targets(
        &self,
        params: PluginShareUpdateTargetsParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_update_targets_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_list(
        &self,
        params: PluginShareListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_checkout(
        &self,
        params: PluginShareCheckoutParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_checkout_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_share_delete(
        &self,
        params: PluginShareDeleteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_share_delete_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn plugin_share_save_response(
        &self,
        params: PluginShareSaveParams,
    ) -> Result<PluginShareSaveResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let PluginShareSaveParams {
            plugin_path,
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        if let Some(remote_plugin_id) = remote_plugin_id.as_deref() {
            validate_share_plugin_id(remote_plugin_id)?;
        }
        if remote_plugin_id.is_some() && (discoverability.is_some() || share_targets.is_some()) {
            return Err(invalid_request(
                "discoverability and shareTargets are only supported when creating a plugin share; use plugin/share/updateTargets to update share settings",
            ));
        }
        if discoverability == Some(PluginShareDiscoverability::Listed) {
            return Err(invalid_request(
                "discoverability LISTED is not supported for plugin/share/save; use UNLISTED or PRIVATE",
            ));
        }
        let share_targets = share_targets
            .map(normalize_client_plugin_share_targets)
            .transpose()?;

        let remote_plugin_service_config = plugin_service_config(&config);
        let access_policy = codex_core_plugins::remote::RemotePluginShareAccessPolicy {
            discoverability: discoverability.map(remote_plugin_share_discoverability),
            share_targets: share_targets.map(remote_plugin_share_targets),
        };
        let result = codex_core_plugins::remote::save_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &plugin_path,
            remote_plugin_id.as_deref(),
            access_policy,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "save remote plugin share"))?;
        let remote_plugin_id = result.remote_plugin_id;
        self.clear_plugin_related_caches();
        Ok(PluginShareSaveResponse {
            remote_plugin_id,
            share_url: result.share_url.unwrap_or_default(),
        })
    }

    async fn plugin_share_update_targets_response(
        &self,
        params: PluginShareUpdateTargetsParams,
    ) -> Result<PluginShareUpdateTargetsResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let PluginShareUpdateTargetsParams {
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        validate_share_plugin_id(&remote_plugin_id)?;
        let share_targets = normalize_client_plugin_share_targets(share_targets)?;

        let remote_plugin_service_config = plugin_service_config(&config);
        let result = codex_core_plugins::remote::update_remote_plugin_share_targets(
            &remote_plugin_service_config,
            auth.as_ref(),
            &remote_plugin_id,
            remote_plugin_share_targets(share_targets),
            remote_plugin_share_update_discoverability(discoverability),
        )
        .await
        .map_err(|err| {
            remote_plugin_catalog_error_to_jsonrpc(err, "update remote plugin share targets")
        })?;
        // This only changes remote sharing metadata, which share reads fetch
        // from the service. It does not publish local executable policy.
        Ok(PluginShareUpdateTargetsResponse {
            principals: result
                .principals
                .into_iter()
                .map(plugin_share_principal_from_remote)
                .collect(),
            discoverability: remote_plugin_share_discoverability_to_info(result.discoverability),
        })
    }

    async fn plugin_share_list_response(
        &self,
        _params: PluginShareListParams,
    ) -> Result<PluginShareListResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let remote_plugin_service_config = plugin_service_config(&config);
        let mut data = codex_core_plugins::remote::list_remote_plugin_shares(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "list remote plugin shares"))?
        .into_iter()
        .map(|summary| {
            let RemoteCatalogPluginShareSummary {
                summary,
                local_plugin_path,
            } = summary;
            let plugin = remote_plugin_summary_to_info(summary);
            PluginShareListItem {
                plugin,
                local_plugin_path,
            }
        })
        .collect::<Vec<_>>();
        hydrate_remote_plugin_local_versions(
            config.codex_home.as_path(),
            data.iter_mut().map(|item| &mut item.plugin).collect(),
        )
        .await?;
        Ok(PluginShareListResponse { data })
    }

    async fn plugin_share_checkout_response(
        &self,
        params: PluginShareCheckoutParams,
    ) -> Result<PluginShareCheckoutResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let PluginShareCheckoutParams { remote_plugin_id } = params;
        validate_share_plugin_id(&remote_plugin_id)?;

        let remote_plugin_service_config = plugin_service_config(&config);
        let result = codex_core_plugins::remote::checkout_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &remote_plugin_id,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "checkout plugin share"))?;
        self.clear_plugin_related_caches();
        Ok(PluginShareCheckoutResponse {
            remote_plugin_id: result.remote_plugin_id,
            plugin_id: result.plugin_id,
            plugin_name: result.plugin_name,
            plugin_path: result.plugin_path,
            marketplace_name: result.marketplace_name,
            marketplace_path: result.marketplace_path,
            remote_version: result.remote_version,
        })
    }

    async fn plugin_share_delete_response(
        &self,
        params: PluginShareDeleteParams,
    ) -> Result<PluginShareDeleteResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        let PluginShareDeleteParams { remote_plugin_id } = params;
        validate_share_plugin_id(&remote_plugin_id)?;

        let remote_plugin_service_config = plugin_service_config(&config);
        codex_core_plugins::remote::delete_remote_plugin_share(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.as_path(),
            &remote_plugin_id,
        )
        .await
        .map_err(|err| remote_plugin_catalog_error_to_jsonrpc(err, "delete remote plugin share"))?;
        self.clear_plugin_related_caches();
        Ok(PluginShareDeleteResponse {})
    }

    async fn load_plugin_share_config_and_auth(
        &self,
    ) -> Result<(Config, Option<CodexAuth>), JSONRPCErrorError> {
        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        let auth = self.auth_manager.auth().await;
        Ok((config, auth))
    }
}

pub(super) async fn load_shared_plugin_ids_by_local_path(
    config: &Config,
) -> Result<std::collections::BTreeMap<AbsolutePathBuf, String>, JSONRPCErrorError> {
    let codex_home = config.codex_home.clone();
    tokio::task::spawn_blocking(move || {
        codex_core_plugins::remote::load_plugin_share_remote_ids_by_local_path(codex_home.as_path())
    })
    .await
    .map_err(|err| internal_error(format!("plugin share mapping worker failed: {err}")))?
    .map_err(|err| {
        internal_error(share_path_mapping_failed(&err))
    })
}

pub(super) fn share_context_for_source(
    source: &MarketplacePluginSource,
    shared_plugin_ids_by_local_path: &std::collections::BTreeMap<AbsolutePathBuf, String>,
) -> Option<PluginShareContext> {
    match source {
        MarketplacePluginSource::Local { path } => shared_plugin_ids_by_local_path
            .get(path)
            .cloned()
            .map(|remote_plugin_id| PluginShareContext {
                remote_plugin_id,
                remote_version: None,
                discoverability: None,
                share_url: None,
                creator_account_user_id: None,
                creator_name: None,
                share_principals: None,
            }),
        MarketplacePluginSource::Git { .. } | MarketplacePluginSource::Npm { .. } => None,
    }
}

pub(super) async fn load_share_context_for_source(
    config: &Config,
    source: &MarketplacePluginSource,
) -> Result<Option<PluginShareContext>, JSONRPCErrorError> {
    if !matches!(source, MarketplacePluginSource::Local { .. }) {
        // Git/npm reads do not depend on the local-path mapping or its errors.
        return Ok(None);
    }
    let mappings = load_shared_plugin_ids_by_local_path(config).await?;
    Ok(share_context_for_source(source, &mappings))
}
