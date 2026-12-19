use super::PluginRequestProcessor;
use super::hydrate_remote_plugin_local_versions;
use super::load_shared_plugin_ids_by_local_path;
use super::local_plugin_interface_to_info;
use super::marketplace_plugin_source_to_info;
use super::remote_plugin_catalog_error_ref_to_jsonrpc;
use super::remote_plugin_catalog_error_to_jsonrpc;
use super::remote_plugin_summary_to_info;
use super::share_context_for_source;
use codex_app_server_protocol_types::MarketplaceLoadErrorInfo;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::RemoteMarketplaceLoadErrorInfo;
use codex_core_plugins::OPENAI_CURATED_MARKETPLACE_NAME;
use codex_core_plugins::PluginListBackgroundTaskOptions;
use codex_core_plugins::PluginMarketplaceScope;
use codex_core_plugins::is_openai_curated_marketplace_name;
use codex_core_plugins::remote::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use codex_core_plugins::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use codex_core_plugins::remote::RemoteMarketplaceLoadFailure;
use crate::error_code::internal_error;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Arc;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexAuth;
use crate::request_processors::Config;
use crate::request_processors::HashSet;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::MarketplaceError;
use crate::request_processors::MarketplaceInterface;
use crate::request_processors::PluginInstalledParams;
use crate::request_processors::PluginInstalledResponse;
use crate::request_processors::PluginListMarketplaceKind;
use crate::request_processors::PluginListParams;
use crate::request_processors::PluginListResponse;
use crate::request_processors::PluginMarketplaceEntry;
use crate::request_processors::PluginSummary;
use crate::request_processors::RemoteMarketplace;
use crate::request_processors::RemoteMarketplaceSource;
use crate::request_processors::RemotePluginCatalogError;
use crate::request_processors::RemotePluginServiceConfig;
use crate::request_processors::Result;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::warn;
use crate::request_processors::workspace_codex_plugins_enabled;

async fn join_plugin_listing_reads<L, R, E>(
    local: impl std::future::Future<Output = Result<L, E>>,
    remote: impl std::future::Future<Output = Result<R, E>>,
) -> Result<(L, R), E> {
    // A local failure remains prompt and authoritative. A remote error must
    // wait for local success, but its I/O can run while local work is pending.
    let (local, remote) = tokio::try_join!(local, async { Ok::<_, E>(remote.await) })?;
    Ok((local, remote?))
}

// Sharing metadata is optional on listings, but its failure stays visible.
async fn load_shared_plugin_ids_for_listing(
    config: &Config,
) -> (
    std::collections::BTreeMap<AbsolutePathBuf, String>,
    Vec<MarketplaceLoadErrorInfo>,
) {
    match load_shared_plugin_ids_by_local_path(config).await {
        Ok(mapping) => (mapping, Vec::new()),
        Err(err) => (
            Default::default(),
            vec![MarketplaceLoadErrorInfo {
                marketplace_path: config.codex_home.clone(),
                message: err.message,
            }],
        ),
    }
}

fn convert_configured_marketplace_plugin_to_plugin_summary(
    plugin: codex_core_plugins::ConfiguredMarketplacePlugin,
    shared_plugin_ids_by_local_path: &std::collections::BTreeMap<AbsolutePathBuf, String>,
) -> PluginSummary {
    let share_context = share_context_for_source(&plugin.source, shared_plugin_ids_by_local_path);
    PluginSummary {
        id: plugin.id,
        remote_plugin_id: None,
        version: None,
        local_version: plugin.local_version,
        installed: plugin.installed,
        enabled: plugin.enabled,
        name: plugin.name,
        share_context,
        source: marketplace_plugin_source_to_info(plugin.source),
        install_policy: plugin.policy.installation.into(),
        install_policy_source: None,
        auth_policy: plugin.policy.authentication.into(),
        availability: PluginAvailability::Available,
        interface: plugin.interface.map(local_plugin_interface_to_info),
        keywords: plugin.keywords,
    }
}

const REMOTE_INSTALLED_PLUGIN_MARKETPLACES: &[&str] = &[
    REMOTE_GLOBAL_MARKETPLACE_NAME,
    REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
    REMOTE_WORKSPACE_MARKETPLACE_NAME,
    REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
    REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
    REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
];

fn filter_openai_curated_installed_conflicts(marketplaces: &mut Vec<PluginMarketplaceEntry>) {
    let local_installed_plugin_names = marketplaces
        .iter()
        .filter(|marketplace| is_openai_curated_marketplace_name(&marketplace.name))
        .flat_map(|marketplace| installed_plugin_names(&marketplace.plugins))
        .collect::<HashSet<_>>();
    let remote_installed_plugin_names = marketplaces
        .iter()
        .find(|marketplace| marketplace.name == REMOTE_GLOBAL_MARKETPLACE_NAME)
        .map(|marketplace| installed_plugin_names(&marketplace.plugins))
        .unwrap_or_default();
    let conflicting_plugin_names = local_installed_plugin_names
        .intersection(&remote_installed_plugin_names)
        .cloned()
        .collect::<HashSet<_>>();
    if conflicting_plugin_names.is_empty() {
        return;
    }

    for marketplace in marketplaces.iter_mut() {
        if !is_openai_curated_marketplace_name(&marketplace.name) {
            continue;
        }
        marketplace
            .plugins
            .retain(|plugin| !plugin.installed || !conflicting_plugin_names.contains(&plugin.name));
    }
    marketplaces.retain(|marketplace| !marketplace.plugins.is_empty());
}

fn installed_plugin_names(plugins: &[PluginSummary]) -> HashSet<String> {
    plugins
        .iter()
        .filter(|plugin| plugin.installed)
        .map(|plugin| plugin.name.clone())
        .collect()
}

impl PluginRequestProcessor {
    pub(crate) async fn plugin_list(
        &self,
        params: PluginListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_installed(
        &self,
        params: PluginInstalledParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_installed_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn plugin_list_response(
        &self,
        params: PluginListParams,
    ) -> Result<PluginListResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginListParams {
            force_refetch,
            cwds,
            marketplace_kinds,
        } = params;
        let roots = cwds.unwrap_or_default();
        let explicit_marketplace_kinds = marketplace_kinds.is_some();
        let marketplace_kinds =
            marketplace_kinds.unwrap_or_else(|| vec![PluginListMarketplaceKind::Local]);
        let include_local = marketplace_kinds.contains(&PluginListMarketplaceKind::Local);
        let config = self.config_manager.load_non_project_config().await.map_config_load_error()?;
        let (scopes, scope_load_errors) = if include_local {
            self.load_marketplace_scopes(&roots, &config).await
        } else {
            (Vec::new(), Vec::new())
        };
        let include_vertical = marketplace_kinds.contains(&PluginListMarketplaceKind::Vertical);
        let empty_response = || PluginListResponse {
            marketplaces: Vec::new(),
            marketplace_load_errors: Vec::new(),
            remote_marketplace_load_errors: Vec::new(),
            featured_plugin_ids: Vec::new(),
        };
        let auth = self.auth_manager.auth().await;
        if !workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await
        {
            return Ok(empty_response());
        }
        let auth_mode = auth.as_ref().map(CodexAuth::auth_mode);
        plugins_manager.set_auth_mode(auth_mode);
        let plugins_input = config.plugins_config_input();
        let include_shared_with_me = marketplace_kinds
            .contains(&PluginListMarketplaceKind::SharedWithMe);
        let include_created_by_me_remote = marketplace_kinds
            .contains(&PluginListMarketplaceKind::CreatedByMeRemote);
        let include_global_remote = !explicit_marketplace_kinds || include_vertical;
        let use_remote_global_catalog = include_global_remote && auth.is_some();
        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
        let local = async {
            let outcome = if include_local {
            let scopes_for_marketplace_listing = scopes.clone();
            let plugins_manager_for_marketplace_listing = plugins_manager.clone();
            let (shared_plugin_ids_by_local_path, share_mapping_errors) =
                load_shared_plugin_ids_for_listing(&config).await;
            let mut outcome = match tokio::task::spawn_blocking(move || {
                let outcome = plugins_manager_for_marketplace_listing
                    .list_marketplaces_for_scopes(
                        &scopes_for_marketplace_listing,
                        // Keep the fallback until a usable remote global catalog exists.
                        /*include_openai_curated*/ true,
                    )?;
                Ok::<
                    (
                        Vec<PluginMarketplaceEntry>,
                        Vec<MarketplaceLoadErrorInfo>,
                    ),
                    MarketplaceError,
                >((
                    outcome
                        .marketplaces
                        .into_iter()
                        .map(|marketplace| PluginMarketplaceEntry {
                            name: marketplace.name,
                            path: Some(marketplace.path),
                            interface: marketplace.interface.map(|interface| {
                                MarketplaceInterface {
                                    display_name: interface.display_name,
                                }
                            }),
                            plugins: marketplace
                                .plugins
                                .into_iter()
                                .map(|plugin| {
                                    convert_configured_marketplace_plugin_to_plugin_summary(
                                        plugin,
                                        &shared_plugin_ids_by_local_path,
                                    )
                                })
                                .collect(),
                        })
                        .collect(),
                    outcome
                        .errors
                        .into_iter()
                        .map(|err| MarketplaceLoadErrorInfo {
                            marketplace_path: err.path,
                            message: err.message,
                        })
                        .collect(),
                ))
            })
            .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(err)) => {
                    return Err(Self::marketplace_error(err, "list marketplace plugins"));
                }
                Err(err) => {
                    return Err(internal_error(format!(
                        "failed to list marketplace plugins: {err}"
                    )));
                }
            };
            outcome.1.extend(share_mapping_errors);
            outcome
        } else {
            (Vec::new(), Vec::new())
        };
            Ok::<_, JSONRPCErrorError>(outcome)
        };

        let remote = async {
            let mut data = Vec::new();
            let mut failures = Vec::new();
            let mut successful_sources = 0;
            let mut global_observation = if use_remote_global_catalog {
                codex_core_plugins::remote::observe_cached_global_remote_plugin_catalog(
                    config.codex_home.as_path(), &remote_plugin_service_config, auth.as_ref(),
                ).await
            } else {
                None
            };
            if force_refetch == Some(true)
                && let Some(observed) = global_observation.as_mut()
            {
                observed.require_refresh();
            }
            // Keep the explicit Vertical auth diagnostic without querying a second catalog.
            if include_vertical && auth.is_none() {
                failures.push((
                    "list OpenAI Curated remote plugin catalog",
                    RemoteMarketplaceLoadFailure {
                        marketplace_names: &[REMOTE_GLOBAL_MARKETPLACE_NAME],
                        error: Arc::new(RemotePluginCatalogError::AuthRequired),
                    },
                ));
            }

            let mut remote_sources = Vec::new();
            if use_remote_global_catalog {
                remote_sources.push(RemoteMarketplaceSource::Global);
            }
            if include_created_by_me_remote {
                remote_sources.push(RemoteMarketplaceSource::CreatedByMeRemote);
            }
            if marketplace_kinds.contains(&PluginListMarketplaceKind::WorkspaceDirectory) {
                remote_sources.push(RemoteMarketplaceSource::WorkspaceDirectory);
            }
            if include_shared_with_me {
                remote_sources.push(RemoteMarketplaceSource::SharedWithMe);
            }
            if !remote_sources.is_empty() {
                match codex_core_plugins::remote::fetch_remote_marketplaces_with_global_cache_observation(
                    &remote_plugin_service_config,
                    auth.as_ref(),
                    &remote_sources,
                    /*global_catalog_cache_path*/ Some(config.codex_home.as_path()),
                    global_observation.as_mut(),
                )
                .await
                {
                    Ok(outcome) => {
                        successful_sources += outcome.successful_sources;
                        data.extend(outcome.marketplaces.into_iter().map(remote_marketplace_to_info));
                        failures.extend(
                            outcome.failures.into_iter().map(|failure| ("list remote plugin catalog", failure)),
                        );
                    }
                    Err(err) if explicit_marketplace_kinds => {
                        return Err(remote_plugin_catalog_error_to_jsonrpc(err, "list remote plugin catalog"));
                    }
                    Err(RemotePluginCatalogError::AuthRequired) => {}
                    Err(err) => return Err(remote_plugin_catalog_error_to_jsonrpc(err, "list remote plugin catalog")),
                }
            }
            if explicit_marketplace_kinds && !include_local && successful_sources == 0
                && let Some((context, failure)) = failures.first()
            {
                return Err(remote_plugin_catalog_error_ref_to_jsonrpc(&failure.error, context));
            }
            let errors = remote_marketplace_load_errors(
                failures.into_iter().map(|(_, failure)| failure),
                |_| true,
            );
            let refresh_global_remote_catalog_cache = global_observation.as_ref().is_some_and(|observed|
                observed.is_cached_for(config.codex_home.as_path(), &remote_plugin_service_config, auth.as_ref()));
            Ok::<_, JSONRPCErrorError>((data, errors, refresh_global_remote_catalog_cache))
        };
        let ((mut data, mut marketplace_load_errors), (remote_data, remote_errors, refresh_global_remote_catalog_cache)) =
            join_plugin_listing_reads(local, remote).await?;
        marketplace_load_errors.extend(scope_load_errors);
        if !explicit_marketplace_kinds
            && use_remote_global_catalog
            && remote_data.iter().any(|marketplace| marketplace.name == REMOTE_GLOBAL_MARKETPLACE_NAME)
        {
            data.retain(|marketplace| marketplace.name != OPENAI_CURATED_MARKETPLACE_NAME);
        }
        data.extend(remote_data);

        if include_local
            || include_created_by_me_remote
            || include_shared_with_me
            || include_global_remote
        {
            let manager = Arc::clone(&plugins_manager);
            let input = plugins_input.clone();
            let background_auth = auth.clone();
            let background_scopes = scopes.clone();
            let callback = self.effective_plugins_changed_callback();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                manager.maybe_start_plugin_list_background_tasks_for_config(
                    &input,
                    background_auth,
                    &background_scopes,
                    PluginListBackgroundTaskOptions {
                        refresh_global_remote_catalog_cache,
                    },
                    Some(callback),
                );
            })
            .await
            {
                warn!(target: "codex_app_server_handlers::request_processors::plugins", %error, "plugin list background registration worker failed");
            }
        }

        let needs_featured_ids = data.iter().any(|marketplace| {
            marketplace.name == OPENAI_CURATED_MARKETPLACE_NAME
                || marketplace.name == REMOTE_GLOBAL_MARKETPLACE_NAME
        });
        let featured = async {
            if !needs_featured_ids {
                return Vec::new();
            }
            match plugins_manager
                .featured_plugin_ids_for_config(&plugins_input, auth.as_ref())
                .await
            {
                Ok(featured_plugin_ids) => featured_plugin_ids,
                Err(err) => {
                    warn!(target: "codex_app_server_handlers::request_processors::plugins",
                        error = %err,
                        "plugin/list featured plugin fetch failed; returning empty featured ids"
                    );
                    Vec::new()
                }
            }
        };

        let versions = hydrate_remote_plugin_local_versions(
            config.codex_home.as_path(),
            data.iter_mut()
                .flat_map(|marketplace| &mut marketplace.plugins)
                .collect(),
        );
        let (featured_plugin_ids, versions) = tokio::join!(featured, versions);
        versions?;
        Ok(PluginListResponse {
            marketplaces: data,
            marketplace_load_errors,
            remote_marketplace_load_errors: remote_errors,
            featured_plugin_ids,
        })
    }

    async fn plugin_installed_response(
        &self,
        params: PluginInstalledParams,
    ) -> Result<PluginInstalledResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginInstalledParams {
            cwds,
            install_suggestion_plugin_names,
        } = params;
        let roots = cwds.unwrap_or_default();
        let install_suggestion_plugin_names = install_suggestion_plugin_names
            .unwrap_or_default()
            .into_iter()
            .collect::<HashSet<_>>();

        let empty_response = || PluginInstalledResponse {
            marketplaces: Vec::new(),
            marketplace_load_errors: Vec::new(),
            remote_marketplace_load_errors: Vec::new(),
        };
        let config = self.config_manager.load_non_project_config().await.map_config_load_error()?;
        let (scopes, scope_load_errors) = self.load_marketplace_scopes(&roots, &config).await;
        let auth = self.auth_manager.auth().await;
        if !workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await
        {
            return Ok(empty_response());
        }
        plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::auth_mode));

        let plugins_input = config.plugins_config_input();
        let manager = Arc::clone(&plugins_manager);
        let input = plugins_input.clone();
        let background_auth = auth.clone();
        let callback = self.effective_plugins_changed_callback();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            manager.maybe_start_remote_installed_plugin_bundle_sync(
                &input,
                background_auth,
                Some(callback),
            );
        })
        .await
        {
            warn!(target: "codex_app_server_handlers::request_processors::plugins", %error, "installed plugin list registration worker failed");
        }

        let ((mut data, mut marketplace_load_errors), (remote, remote_errors)) = join_plugin_listing_reads(
            self.load_local_installed_and_suggested_plugins(
                plugins_manager.clone(),
                &config,
                scopes,
                install_suggestion_plugin_names,
            ),
            async {
                Ok::<_, JSONRPCErrorError>(self.load_remote_installed_plugins(
                    plugins_manager,
                    &plugins_input,
                    REMOTE_INSTALLED_PLUGIN_MARKETPLACES,
                    auth.as_ref(),
                ).await)
            },
        ).await?;
        marketplace_load_errors.extend(scope_load_errors);
        data.extend(remote);
        filter_openai_curated_installed_conflicts(&mut data);

        hydrate_remote_plugin_local_versions(
            config.codex_home.as_path(),
            data.iter_mut()
                .flat_map(|marketplace| &mut marketplace.plugins)
                .collect(),
        )
        .await?;
        Ok(PluginInstalledResponse {
            marketplaces: data,
            marketplace_load_errors,
            remote_marketplace_load_errors: remote_errors,
        })
    }

    async fn load_local_installed_and_suggested_plugins(
        &self,
        plugins_manager: Arc<codex_core_plugins::PluginsManager>,
        config: &Config,
        scopes: Vec<PluginMarketplaceScope>,
        install_suggestion_plugin_names: HashSet<String>,
    ) -> Result<
        (
            Vec<PluginMarketplaceEntry>,
            Vec<MarketplaceLoadErrorInfo>,
        ),
        JSONRPCErrorError,
    > {
        let (shared_plugin_ids_by_local_path, share_mapping_errors) =
            load_shared_plugin_ids_for_listing(config).await;
        let mut outcome = match tokio::task::spawn_blocking(move || {
            let outcome = plugins_manager.list_marketplaces_for_scopes(
                &scopes,
                /*include_openai_curated*/ true,
            )?;
            Ok::<
                (
                    Vec<PluginMarketplaceEntry>,
                    Vec<MarketplaceLoadErrorInfo>,
                ),
                MarketplaceError,
            >((
                outcome
                    .marketplaces
                    .into_iter()
                    .filter_map(|marketplace| {
                        let plugins = marketplace
                            .plugins
                            .into_iter()
                            .filter(|plugin| {
                                plugin.installed
                                    || install_suggestion_plugin_names.contains(&plugin.name)
                            })
                            .map(|plugin| {
                                convert_configured_marketplace_plugin_to_plugin_summary(
                                    plugin,
                                    &shared_plugin_ids_by_local_path,
                                )
                            })
                            .collect::<Vec<_>>();

                        (!plugins.is_empty()).then_some(PluginMarketplaceEntry {
                            name: marketplace.name,
                            path: Some(marketplace.path),
                            interface: marketplace.interface.map(|interface| {
                                MarketplaceInterface {
                                    display_name: interface.display_name,
                                }
                            }),
                            plugins,
                        })
                    })
                    .collect(),
                outcome
                    .errors
                    .into_iter()
                    .map(|err| MarketplaceLoadErrorInfo {
                        marketplace_path: err.path,
                        message: err.message,
                    })
                    .collect(),
            ))
        })
        .await
        {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => Err(Self::marketplace_error(
                err,
                "list installed and suggested marketplace plugins",
            )),
            Err(err) => Err(internal_error(format!(
                "failed to list installed and suggested plugins: {err}"
            ))),
        }?;
        outcome.1.extend(share_mapping_errors);
        Ok(outcome)
    }

    async fn load_remote_installed_plugins(
        &self,
        plugins_manager: Arc<codex_core_plugins::PluginsManager>,
        plugins_input: &codex_core_plugins::PluginsConfigInput,
        visible_marketplaces: &[&str],
        auth: Option<&CodexAuth>,
    ) -> (Vec<PluginMarketplaceEntry>, Vec<RemoteMarketplaceLoadErrorInfo>) {
        if visible_marketplaces.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if let Some(remote_marketplaces) =
            plugins_manager.build_remote_installed_plugin_marketplaces_from_cache(visible_marketplaces)
        {
            return (
                remote_marketplaces
                    .into_iter()
                    .map(remote_marketplace_to_info)
                    .collect(),
                Vec::new(),
            );
        }

        match plugins_manager
            .build_and_cache_remote_installed_plugin_marketplaces(
                plugins_input,
                auth,
                visible_marketplaces,
                Some(self.effective_plugins_changed_callback()),
            )
            .await
        {
            Ok(outcome) => (
                outcome
                    .marketplaces
                    .into_iter()
                    .map(remote_marketplace_to_info)
                    .collect(),
                remote_marketplace_load_errors(outcome.failures, |name| {
                    visible_marketplaces.contains(&name)
                }),
            ),
            Err(
                RemotePluginCatalogError::AuthRequired
               ,
            ) => (Vec::new(), Vec::new()),
            Err(err) => (
                Vec::new(),
                visible_marketplaces
                    .iter()
                    .map(|name| remote_marketplace_load_error(name, &err))
                    .collect(),
            ),
        }
    }
}

fn remote_marketplace_load_errors(
    failures: impl IntoIterator<Item = RemoteMarketplaceLoadFailure>,
    include: impl Fn(&str) -> bool,
) -> Vec<RemoteMarketplaceLoadErrorInfo> {
    let mut errors = Vec::new();
    for failure in failures {
        for name in failure
            .marketplace_names
            .iter()
            .copied()
            .filter(|name| include(name))
        {
            errors.push(remote_marketplace_load_error(name, &failure.error));
        }
    }
    errors
}

fn remote_marketplace_load_error(
    name: &str,
    error: &RemotePluginCatalogError,
) -> RemoteMarketplaceLoadErrorInfo {
    warn!(target: "codex_app_server_handlers::request_processors::plugins", marketplace = name, %error, "failed to load remote marketplace");
    RemoteMarketplaceLoadErrorInfo {
        remote_marketplace_name: name.to_string(),
        message: format!("failed to load remote marketplace {name}"),
        error: error.error_data(),
    }
}

fn remote_marketplace_to_info(marketplace: RemoteMarketplace) -> PluginMarketplaceEntry {
    PluginMarketplaceEntry {
        name: marketplace.name,
        path: None,
        interface: Some(MarketplaceInterface {
            display_name: Some(marketplace.display_name),
        }),
        plugins: marketplace
            .plugins
            .into_iter()
            .map(remote_plugin_summary_to_info)
            .collect(),
    }
}
