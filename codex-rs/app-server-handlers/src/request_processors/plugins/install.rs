use super::PluginRequestProcessor;
use super::plugin_app_category_by_id_from_value;
use super::plugin_service_config;
use super::remote_plugin_catalog_error_to_jsonrpc;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_core_plugins::marketplace::MarketplacePluginAuthPolicy;
use codex_core_plugins::remote::is_valid_remote_plugin_id;
use codex_core_plugins::remote::validate_remote_plugin_id;
use codex_core_plugins::remote_bundle::RemotePluginBundleInstallError;
use codex_core_plugins::remote_bundle::remote_cache_mutation_failed;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_protocol::timing::observations;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::request_processors::AppSummary;
use crate::request_processors::Arc;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexAuth;
use crate::request_processors::Config;
use crate::request_processors::CorePluginInstallError;
use crate::request_processors::CorePluginUninstallError;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Path;
use crate::request_processors::PluginInstallParams;
use crate::request_processors::PluginInstallRequest;
use crate::request_processors::PluginInstallResponse;
use crate::request_processors::PluginReadRequest;
use crate::request_processors::PluginUninstallParams;
use crate::request_processors::PluginUninstallResponse;
use crate::request_processors::RemotePluginCatalogError;
use crate::request_processors::Result;
use crate::request_processors::connectors;
use crate::request_processors::load_latest_config;
use crate::request_processors::warn;
use crate::request_processors::workspace_codex_plugins_enabled;

const PLUGINS_DISABLED: &str = "Codex plugins are disabled for this workspace";
const PLUGIN_AUTH_CHANGED: &str = "authentication changed; retry the plugin request";
const INVALID_REMOTE_PLUGIN_ID: &str = "invalid remote plugin id";

fn plugin_install_failed(err: &impl std::fmt::Display) -> String {
    format!("failed to install plugin: {err}")
}

fn plugin_uninstall_failed(err: &impl std::fmt::Display) -> String {
    format!("failed to uninstall plugin: {err}")
}

async fn installed_app_summaries(
    config: &Config,
    plugin_apps: &[codex_plugin::AppConnectorId],
    app_category_by_id: &HashMap<String, String>,
) -> Vec<AppSummary> {
    if plugin_apps.is_empty() {
        return Vec::new();
    }
    let all_connectors = connectors::list_cached_connector_directory(config)
        .await
        .unwrap_or_default();
    // This helper already supplies summaries (including install URLs)
    // for authoritative IDs missing from the cached directory.
    connectors::connectors_for_plugin_apps(all_connectors, plugin_apps)
        .into_iter()
        .map(|connector| {
            let category = app_category_by_id
                .get(&connector.id)
                .cloned()
                .or_else(|| connector.category());
            AppSummary {
                category,
                id: connector.id,
                name: connector.name,
                description: connector.description,
                install_url: connector.install_url,
            }
        })
        .collect()
}

impl PluginRequestProcessor {
    pub(crate) async fn plugin_install(
        &self,
        params: PluginInstallParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_install_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_uninstall(
        &self,
        params: PluginUninstallParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_uninstall_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn plugin_install_response(
        &self,
        params: PluginInstallParams,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        // This begins before config loading, which can itself wait on the
        // writer lock. Publication-only probes cannot prove this admission.
        let observation = observations::Span::start_queued(
            "plugin_install", "", "", &observations::next_instance().to_string(),
            serde_json::Value::Null);
        let PluginInstallParams {
            marketplace_path,
            remote_marketplace_name,
            plugin_name,
            install_attempt_id,
        } = params;
        let marketplace_path = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => marketplace_path,
            (None, Some(remote_marketplace_name)) => {
                observation.finish("handed_to_remote_install", serde_json::Value::Null);
                return self
                    .remote_plugin_install_response(remote_marketplace_name, plugin_name, install_attempt_id)
                    .await;
            }
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/install requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = marketplace_path.as_path().parent().map(Path::to_path_buf);
        let config = load_latest_config(&self.config_manager, config_cwd.clone()).await?;
        let auth = self.auth_manager.auth().await;

        if !workspace_codex_plugins_enabled(
            &self.thread_manager, &config,
            auth.as_ref(),
            &self.workspace_settings_cache,
        )
        .await
        {
            return Err(invalid_request(
                PLUGINS_DISABLED,
            ));
        }

        let plugins_manager = self.thread_manager.plugins_manager();
        let marketplace_display = marketplace_path.display().to_string();
        let request = PluginInstallRequest {
            plugin_name: plugin_name.clone(),
            marketplace_path: marketplace_path.clone(),
        };

        let result = match plugins_manager
            .install_plugin(&config.config_layer_stack, request)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(target: "codex_app_server_handlers::request_processors::plugins",
                    marketplace = %marketplace_display,
                    plugin_name = %plugin_name,
                    "{}", plugin_install_failed(&err)
                );
                return Err(Self::plugin_install_error(err));
            }
        };
        self.on_effective_plugins_changed();
        let config = load_latest_config(&self.config_manager, config_cwd)
            .await
            .unwrap_or_else(|err| {
                warn!(target: "codex_app_server_handlers::request_processors::plugins", "failed to reload config after plugin install, using current config: {err:?}");
                config
            });
        // Nothing tells whether an app is connected already. A plugin that wants its apps
        // connected at installation therefore names all of them.
        let apps_needing_auth = if result.auth_policy == MarketplacePluginAuthPolicy::OnInstall {
            let request = PluginReadRequest { plugin_name, marketplace_path };
            match plugins_manager
                .read_plugin_for_config(&config.plugins_config_input(), &request)
                .await
            {
                Ok(outcome) => {
                    installed_app_summaries(
                        &config,
                        &outcome.plugin.apps,
                        &outcome.plugin.app_category_by_id,
                    )
                    .await
                }
                Err(err) => {
                    warn!(target: "codex_app_server_handlers::request_processors::plugins", "failed to read the apps of an installed plugin: {err}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        observation.finish("installed", serde_json::Value::Null);
        Ok(PluginInstallResponse {
            auth_policy: result.auth_policy.into(),
            apps_needing_auth,
        })
    }

    async fn remote_plugin_mutation_auth(
        &self,
        auth_epoch: u64,
    ) -> Result<Option<CodexAuth>, JSONRPCErrorError> {
        // Refresh as usual, then obtain credentials only for the identity that
        // admitted the mutation. The config load and refresh can both yield.
        let signed_in = self.auth_manager.auth().await.is_some();
        // A later epoch of the same identity only learned its account id.
        let auth_epoch = self
            .auth_manager
            .with_policy_identity(|identity| {
                identity.includes(auth_epoch).then_some(identity.current_epoch)
            })
            .map_err(|error| internal_error(error.to_string()))?
            .ok_or_else(|| invalid_request(PLUGIN_AUTH_CHANGED))?;
        if signed_in {
            self.auth_manager
                .with_usable_auth(auth_epoch, |auth, _, _| auth.clone())
                .map(Some)
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        invalid_request(PLUGIN_AUTH_CHANGED)
                    } else {
                        internal_error(error.to_string())
                    }
                })
        } else {
            self.auth_manager
                .with_policy_auth_epoch(auth_epoch, || None)
                .map_err(|_| invalid_request(PLUGIN_AUTH_CHANGED))
        }
    }

    async fn remote_plugin_install_response(
        &self,
        remote_marketplace_name: String,
        remote_plugin_id: String,
        install_attempt_id: Option<String>,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        let auth_epoch = self.auth_manager.with_policy_identity(|identity| identity.current_epoch)
            .map_err(|error| internal_error(error.to_string()))?;
        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        validate_remote_plugin_id(&remote_plugin_id)?;

        let auth = self.remote_plugin_mutation_auth(auth_epoch).await?;
        if !workspace_codex_plugins_enabled(
            &self.thread_manager, &config,
            auth.as_ref(),
            &self.workspace_settings_cache,
        ).await {
            return Err(invalid_request(PLUGINS_DISABLED));
        }
        let remote_plugin_service_config = plugin_service_config(&config);
        let remote_detail =
            codex_core_plugins::remote::fetch_remote_plugin_detail_with_download_urls(
                &remote_plugin_service_config,
                auth.as_ref(),
                &remote_plugin_id,
            )
            .await
            .map_err(|err| {
                let error_type = err.telemetry_type();
                self.track_plugin_install_failed_for_remote_plugin(
                    &remote_plugin_id,
                    &remote_marketplace_name,
                    /*plugin_id*/ None,
                    error_type,
                    /*sub_error_type*/ None,
                    err.to_string(),
                );
                remote_plugin_catalog_error_to_jsonrpc(
                    err,
                    "read remote plugin details before install",
                )
            })?;
        let actual_remote_marketplace_name = remote_detail.marketplace_name.clone();
        let remote_plugin_name = remote_detail.summary.name.clone();
        let resolved_plugin_id = PluginId::parse(&remote_detail.summary.id).map_err(|err| {
            internal_error(format!(
                "invalid resolved plugin id `{}`: {err}",
                remote_detail.summary.id
            ))
        })?;
        if remote_detail.summary.availability == PluginAvailability::DisabledByAdmin {
            return Err(invalid_request(format!(
                "remote plugin {remote_plugin_id} is disabled by admin"
            )));
        }
        if remote_detail.summary.install_policy == PluginInstallPolicy::NotAvailable {
            return Err(invalid_request(format!(
                "remote plugin {remote_plugin_id} is not available for install"
            )));
        }
        // Direct install writes the same cache tree that installed-plugin sync
        // prunes before the backend installed snapshot can include this plugin.
        let _remote_plugin_cache_mutation =
            codex_core_plugins::remote::mark_remote_plugin_cache_mutation_in_flight(
                config.codex_home.as_path(),
                &actual_remote_marketplace_name,
                &remote_plugin_name,
            )
            .await
            .map_err(|error| {
                internal_error(remote_cache_mutation_failed(&error))
            })?;
        let bundle_error = |err: RemotePluginBundleInstallError| {
            let error_type = remote_plugin_bundle_install_error_type(&err);
            let sub_error_type = err.sub_error_type();
            self.track_plugin_install_failed_for_remote_plugin(
                &remote_plugin_id,
                &actual_remote_marketplace_name,
                Some(&resolved_plugin_id),
                error_type,
                sub_error_type,
                err.to_string(),
            );
            remote_plugin_bundle_install_error_to_jsonrpc(err)
        };
        let validated_bundle = codex_core_plugins::remote_bundle::validate_remote_plugin_bundle(
            &remote_plugin_id,
            &actual_remote_marketplace_name,
            &remote_plugin_name,
            remote_detail.release_version.as_deref(),
            remote_detail.bundle_download_url.as_deref(),
            remote_detail.app_manifest.clone(),
        )
        .map_err(bundle_error)?;

        let result = codex_core_plugins::remote_bundle::download_and_install_remote_plugin_bundle(
            config.codex_home.to_path_buf(),
            validated_bundle,
            remote_plugin_service_config.http_clients(),
        )
        .await
        .map_err(bundle_error)?;

        // Cache first so a backend install cannot succeed when local materialization fails.
        // If this backend call fails, the cache entry is harmless because remote installed state
        // is still backend-gated.
        let install_result = codex_core_plugins::remote::install_remote_plugin(
            &remote_plugin_service_config,
            auth.as_ref(),
            &remote_plugin_id,
            install_attempt_id.as_deref(),
        )
        .await
        .map_err(|err| {
            let error_type = err.telemetry_type();
            self.track_plugin_install_failed_for_remote_plugin(
                &remote_plugin_id,
                &actual_remote_marketplace_name,
                Some(&result.plugin_id),
                error_type,
                /*sub_error_type*/ None,
                err.to_string(),
            );
            remote_plugin_catalog_error_to_jsonrpc(err, "install remote plugin")
        })?;

        self.auth_manager.with_policy_identity(|identity| {
            if !identity.includes(auth_epoch) { return; }
            self.thread_manager.plugins_manager().maybe_start_remote_installed_plugins_cache_refresh_after_mutation(
                &config.plugins_config_input(),
                auth.clone(),
                Some(self.effective_plugins_changed_callback()),
            );
        }).map_err(|error| internal_error(error.to_string()))?;

        let plugin_metadata = self
            .thread_manager
            .plugins_manager()
            .telemetry_metadata_for_installed_plugin_with_remote_id(
                &result.plugin_id,
                &remote_plugin_id,
            )
            .await;
        self.analytics_events_client
            .track_plugin_installed(plugin_metadata);

        let apps_needing_auth = if let Some(app_ids_needing_auth) =
            install_result.app_ids_needing_auth
        {
            if app_ids_needing_auth.is_empty() {
                Vec::new()
            } else {
                let plugin_apps = app_ids_needing_auth
                    .into_iter()
                    .map(codex_plugin::AppConnectorId)
                    .collect::<Vec<_>>();
                let app_category_by_id = remote_detail
                    .app_manifest
                    .as_ref()
                    .map(plugin_app_category_by_id_from_value)
                    .unwrap_or_default();
                installed_app_summaries(&config, &plugin_apps, &app_category_by_id).await
            }
        } else {
            Vec::new()
        };

        Ok(PluginInstallResponse {
            auth_policy: remote_detail.summary.auth_policy,
            apps_needing_auth,
        })
    }

    fn track_plugin_install_failed_for_remote_plugin(
        &self,
        remote_plugin_id: &str,
        marketplace_name: &str,
        plugin_id: Option<&PluginId>,
        error_type: &'static str,
        sub_error_type: Option<String>,
        error_message: String,
    ) {
        tracing::warn!(target: "codex_app_server_handlers::request_processors::plugins",
            remote_plugin_id = %remote_plugin_id,
            marketplace_name = %marketplace_name,
            error_type = %error_type,
            sub_error_type = sub_error_type.as_deref(),
            error = %error_message,
            "remote plugin install failed"
        );
        let plugin = if let Some(plugin_id) = plugin_id {
            self.thread_manager
                .plugins_manager()
                .telemetry_metadata_for_plugin_id_with_remote_id(plugin_id, remote_plugin_id)
        } else {
            PluginTelemetryMetadata {
                plugin_id: None,
                remote_plugin_id: Some(remote_plugin_id.to_string()),
                capability_summary: None,
            }
        };
        self.analytics_events_client.track_plugin_install_failed(
            plugin,
            error_type.to_string(),
        );
    }

    async fn plugin_uninstall_response(
        &self,
        params: PluginUninstallParams,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let PluginUninstallParams { plugin_id } = params;
        if is_valid_remote_plugin_id(&plugin_id) {
            return self.remote_plugin_uninstall_response(plugin_id).await;
        }
        let plugins_manager = self.thread_manager.plugins_manager();

        plugins_manager
            .uninstall_plugin(plugin_id)
            .await
            .map_err(Self::plugin_uninstall_error)?;
        self.on_effective_plugins_changed();
        Ok(PluginUninstallResponse {})
    }

    fn plugin_install_error(err: CorePluginInstallError) -> JSONRPCErrorError {
        if err.is_invalid_request() {
            return invalid_request(err.to_string());
        }

        match err {
            CorePluginInstallError::Marketplace(err) => {
                Self::marketplace_error(err, "install plugin")
            }
            CorePluginInstallError::Config(err) => {
                internal_error(format!("failed to persist installed plugin config: {err}"))
            }
            CorePluginInstallError::Join(err) => {
                internal_error(plugin_install_failed(&err))
            }
            CorePluginInstallError::Store(err) => {
                internal_error(plugin_install_failed(&err))
            }
        }
    }

    fn plugin_uninstall_error(err: CorePluginUninstallError) -> JSONRPCErrorError {
        match err {
            CorePluginUninstallError::Config(err) => {
                internal_error(format!("failed to clear plugin config: {err}"))
            }
            CorePluginUninstallError::Join(err) => {
                internal_error(plugin_uninstall_failed(&err))
            }
            CorePluginUninstallError::Store(err) => {
                internal_error(plugin_uninstall_failed(&err))
            }
            CorePluginUninstallError::InvalidPluginId(_) => invalid_request(INVALID_REMOTE_PLUGIN_ID),
        }
    }

    async fn remote_plugin_uninstall_response(
        &self,
        plugin_id: String,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let auth_epoch = self.auth_manager.with_policy_identity(|identity| identity.current_epoch)
            .map_err(|error| internal_error(error.to_string()))?;
        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;

        let auth = self.remote_plugin_mutation_auth(auth_epoch).await?;
        let remote_plugin_service_config = plugin_service_config(&config);
        let uninstall_target = codex_core_plugins::remote::resolve_remote_plugin_uninstall_target(
            &remote_plugin_service_config,
            auth.as_ref(),
            &plugin_id,
        )
        .await
        .map_err(|err| {
            remote_plugin_catalog_error_to_jsonrpc(err, "resolve remote plugin before uninstall")
        })?;
        let plugins_manager = self.thread_manager.plugins_manager();
        let mut plugin_telemetry = plugins_manager
            .telemetry_metadata_for_installed_plugin_with_remote_id(
                &uninstall_target.plugin_id,
                &uninstall_target.remote_plugin_id,
            )
            .await;
        if plugin_telemetry.capability_summary.is_none() {
            plugin_telemetry.capability_summary =
                Some(uninstall_target.fallback_capability_summary.clone());
        }
        let uninstall_result = codex_core_plugins::remote::uninstall_remote_plugin(
            &remote_plugin_service_config,
            auth.as_ref(),
            config.codex_home.to_path_buf(),
            uninstall_target,
        )
        .await;

        // Cache cleanup begins only after the remote mutation has committed.
        let committed = matches!(
            &uninstall_result,
            Ok(()) | Err(RemotePluginCatalogError::CacheRemove(_))
        );
        if committed {
            self.analytics_events_client
                .track_plugin_uninstalled(plugin_telemetry);
            let auth_manager = Arc::clone(&self.auth_manager);
            let input = config.plugins_config_input();
            let callback = self.effective_plugins_changed_callback();
            let cache_changed = tokio::task::spawn_blocking(move || {
                auth_manager.with_policy_identity(|identity| {
                    if !identity.includes(auth_epoch) {
                        return false;
                    }
                    let cache_changed = plugins_manager.clear_remote_installed_plugins_cache();
                    plugins_manager.maybe_start_remote_installed_plugins_cache_refresh_after_mutation(
                        &input,
                        auth.clone(),
                        Some(Arc::clone(&callback)),
                    );
                    plugins_manager.maybe_start_remote_installed_plugin_bundle_sync(
                        &input,
                        auth,
                        Some(callback),
                    );
                    cache_changed
                })
            })
            .await
            .map_err(|error| internal_error(error.to_string()))?
            .map_err(|error| internal_error(error.to_string()))?;
            // Config publication takes its loader lock before entering the auth
            // fence. Invalidate only after releasing the auth guard above.
            if cache_changed {
                self.on_effective_plugins_changed();
            }
        }

        match uninstall_result {
            Ok(()) => {}
            Err(RemotePluginCatalogError::CacheRemove(err)) => {
                warn!(target: "codex_app_server_handlers::request_processors::plugins",
                    "remote plugin uninstall committed but local cache cleanup failed; scheduled reconciliation: {err}"
                );
            }
            Err(err) => {
                return Err(remote_plugin_catalog_error_to_jsonrpc(
                    err,
                    "uninstall remote plugin",
                ));
            }
        }
        Ok(PluginUninstallResponse {})
    }
}

fn remote_plugin_bundle_install_error_type(err: &RemotePluginBundleInstallError) -> &'static str {
    match err {
        RemotePluginBundleInstallError::HttpClient(_) => "remote_bundle_http_client",
        RemotePluginBundleInstallError::MissingReleaseVersion { .. } => {
            "remote_bundle_missing_release_version"
        }
        RemotePluginBundleInstallError::InvalidReleaseVersion { .. } => {
            "remote_bundle_invalid_release_version"
        }
        RemotePluginBundleInstallError::MissingBundleDownloadUrl { .. } => {
            "remote_bundle_missing_download_url"
        }
        RemotePluginBundleInstallError::InvalidBundleDownloadUrl { .. } => {
            "remote_bundle_invalid_download_url"
        }
        RemotePluginBundleInstallError::UnsupportedBundleDownloadUrlScheme { .. } => {
            "remote_bundle_unsupported_download_url_scheme"
        }
        RemotePluginBundleInstallError::InvalidPluginId { .. } => "remote_bundle_invalid_plugin_id",
        RemotePluginBundleInstallError::DownloadRequest { .. } => "remote_bundle_download_request",
        RemotePluginBundleInstallError::DownloadStatus { .. } => "remote_bundle_download_status",
        RemotePluginBundleInstallError::DownloadBody { .. } => "remote_bundle_download_body",
        RemotePluginBundleInstallError::DownloadTooLarge { .. } => {
            "remote_bundle_download_too_large"
        }
        RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl { .. } => {
            "remote_bundle_unsupported_download_final_url"
        }
        RemotePluginBundleInstallError::ExtractedBundleTooLarge { .. } => {
            "remote_bundle_extracted_too_large"
        }
        RemotePluginBundleInstallError::Io { .. } => "remote_bundle_io",
        RemotePluginBundleInstallError::InvalidBundle(_) => "remote_bundle_invalid_bundle",
        RemotePluginBundleInstallError::Store(_) => "remote_bundle_store",
    }
}

fn remote_plugin_bundle_install_error_to_jsonrpc(
    err: codex_core_plugins::remote_bundle::RemotePluginBundleInstallError,
) -> JSONRPCErrorError {
    internal_error(format!("install remote plugin bundle: {err}"))
}
