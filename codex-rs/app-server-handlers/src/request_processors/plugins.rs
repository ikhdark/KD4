mod install;
mod listing;
mod sharing;

use super::config_errors::ConfigLoadResultExt;
use super::AbsolutePathBuf;
use super::AnalyticsEventsClient;
use super::AppSummary;
use super::AppTemplateSummary;
use super::AppTemplateUnavailableReason;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::Config;
use super::ConfigManager;
use super::HashMap;
use super::HashSet;
use super::JSONRPCErrorError;
use super::MarketplaceError;
use super::MarketplacePluginSource;
use super::Path;
use super::PathBuf;
use super::PluginDetail;
use super::PluginInterface;
use super::PluginManifestInterface;
use super::PluginReadParams;
use super::PluginReadRequest;
use super::PluginReadResponse;
use super::PluginShareContext;
use super::PluginShareDiscoverability;
use super::PluginSharePrincipal;
use super::PluginSharePrincipalType;
use super::PluginSkillReadParams;
use super::PluginSkillReadResponse;
use super::PluginSource;
use super::PluginSummary;
use super::RemoteCatalogPluginDetail;
use super::RemoteCatalogPluginShareContext;
use super::RemoteCatalogPluginSummary;
use super::RemotePluginCatalogError;
use super::RemotePluginServiceConfig;
use super::Result;
use super::SkillSummary;
use super::ThreadManager;
use super::connectors;
use super::warn;
use super::workspace_settings;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_app_server_protocol_types::MarketplaceLoadErrorInfo;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginRemoteErrorReason;
use codex_app_server_protocol_types::PluginSharePrincipalRole;
use codex_core_plugins::PluginMarketplaceScope;
use codex_core_plugins::remote::RemoteAppTemplateUnavailableReason;
use codex_core_plugins::remote::validate_remote_plugin_id;
use codex_plugin::PluginId;

#[derive(Clone)]
pub(crate) struct PluginRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    analytics_events_client: AnalyticsEventsClient,
    config_manager: ConfigManager,
    workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
}

fn plugin_skills_to_info<'a>(
    skills: impl Iterator<Item = &'a codex_core::skills::SkillMetadata>,
    disabled_skill_paths: &HashSet<AbsolutePathBuf>,
) -> Vec<SkillSummary> {
    skills
        .map(|skill| SkillSummary {
            name: skill.name.clone(),
            description: skill.description.clone(),
            short_description: skill.short_description.clone(),
            interface: skill.interface.clone().map(|interface| {
                codex_app_server_protocol_types::SkillInterface {
                    display_name: interface.display_name,
                    short_description: interface.short_description,
                    icon_small: interface.icon_small,
                    icon_large: interface.icon_large,
                    brand_color: interface.brand_color,
                    default_prompt: interface.default_prompt,
                }
            }),
            path: Some(skill.path_to_skills_md.clone()),
            enabled: !disabled_skill_paths.contains(&skill.path_to_skills_md),
        })
        .collect()
}

fn local_plugin_interface_to_info(interface: PluginManifestInterface) -> PluginInterface {
    PluginInterface {
        display_name: interface.display_name,
        short_description: interface.short_description,
        long_description: interface.long_description,
        developer_name: interface.developer_name,
        category: interface.category,
        capabilities: interface.capabilities,
        website_url: interface.website_url,
        privacy_policy_url: interface.privacy_policy_url,
        terms_of_service_url: interface.terms_of_service_url,
        default_prompt: interface.default_prompt,
        brand_color: interface.brand_color,
        composer_icon: interface.composer_icon,
        composer_icon_url: None,
        logo: interface.logo,
        logo_dark: interface.logo_dark,
        logo_url: None,
        logo_url_dark: None,
        screenshots: interface.screenshots,
        screenshot_urls: Vec::new(),
    }
}

fn marketplace_plugin_source_to_info(source: MarketplacePluginSource) -> PluginSource {
    match source {
        MarketplacePluginSource::Local { path } => PluginSource::Local { path },
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => PluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        },
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => PluginSource::Npm {
            package,
            version,
            // Marketplace loading validates the URL but preserves its spelling
            // for npm. The wire registry field requires a serialized HTTPS URI.
            registry: registry
                .and_then(|registry| url::Url::parse(&registry).ok())
                .map(|registry| registry.to_string()),
        },
    }
}

async fn load_shared_plugin_ids_by_local_path(
    config: &Config,
) -> Result<std::collections::BTreeMap<AbsolutePathBuf, String>, JSONRPCErrorError> {
    let codex_home = config.codex_home.clone();
    tokio::task::spawn_blocking(move || {
        codex_core_plugins::remote::load_plugin_share_remote_ids_by_local_path(codex_home.as_path())
    })
    .await
    .map_err(|err| internal_error(format!("plugin share mapping worker failed: {err}")))?
    .map_err(|err| {
        internal_error(format!(
            "failed to load plugin share local path mapping: {err}"
        ))
    })
}

fn share_context_for_source(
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

async fn load_share_context_for_source(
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

async fn hydrate_remote_plugin_local_versions(
    codex_home: &Path,
    plugins: Vec<&mut PluginSummary>,
) -> Result<(), JSONRPCErrorError> {
    let plugins = plugins
        .into_iter()
        .filter(|plugin| matches!(plugin.source, PluginSource::Remote))
        .collect::<Vec<_>>();
    if plugins.is_empty() {
        return Ok(());
    }
    let identities = plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), plugin.remote_plugin_id.clone()))
        .collect::<Vec<_>>();
    let codex_home = codex_home.to_path_buf();
    // Remote account state cannot establish the package present on this device.
    // Reuse Store's active-version selection and read all local evidence off the async worker.
    let versions = tokio::task::spawn_blocking(move || {
        let store = codex_core_plugins::store::PluginStore::new(codex_home);
        identities
            .into_iter()
            .map(|(id, remote_id)| {
                let id = PluginId::parse(&id).ok()?;
                store.committed_remote_local_version(&id, remote_id.as_deref())
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|err| internal_error(format!("failed to read local plugin versions: {err}")))?;
    for (plugin, version) in plugins.into_iter().zip(versions) {
        plugin.local_version = version;
    }
    Ok(())
}

fn plugin_share_principal_role_from_remote(
    role: codex_core_plugins::remote::RemotePluginSharePrincipalRole,
) -> PluginSharePrincipalRole {
    match role {
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Reader => {
            PluginSharePrincipalRole::Reader
        }
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Editor => {
            PluginSharePrincipalRole::Editor
        }
        codex_core_plugins::remote::RemotePluginSharePrincipalRole::Owner => {
            PluginSharePrincipalRole::Owner
        }
    }
}

fn plugin_share_principal_from_remote(
    principal: codex_core_plugins::remote::RemotePluginSharePrincipal,
) -> PluginSharePrincipal {
    PluginSharePrincipal {
        principal_type: match principal.principal_type {
            codex_core_plugins::remote::RemotePluginSharePrincipalType::User => {
                PluginSharePrincipalType::User
            }
            codex_core_plugins::remote::RemotePluginSharePrincipalType::Group => {
                PluginSharePrincipalType::Group
            }
            codex_core_plugins::remote::RemotePluginSharePrincipalType::Workspace => {
                PluginSharePrincipalType::Workspace
            }
        },
        principal_id: principal.principal_id,
        role: plugin_share_principal_role_from_remote(principal.role),
        name: principal.name,
    }
}

impl PluginRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        analytics_events_client: AnalyticsEventsClient,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            analytics_events_client,
            config_manager,
            workspace_settings_cache,
        }
    }

    pub(crate) async fn plugin_read(
        &self,
        params: PluginReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_read_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn plugin_skill_read(
        &self,
        params: PluginSkillReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.plugin_skill_read_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) fn effective_plugins_changed_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        // The plugin manager stores this callback and is itself owned by the
        // thread manager. Retaining the latter here pins its RPC sender forever.
        let thread_manager = Arc::downgrade(&self.thread_manager);
        let config_manager = self.config_manager.clone();
        Arc::new(move || {
            let Some(thread_manager) = thread_manager.upgrade() else {
                return;
            };
            // Fired by background plugin refreshes (startup sync, remote
            // installed-plugin fetch, marketplace auto-upgrade, list-triggered
            // cache refreshes). Config does not depend on plugin state, so these
            // must not advance the policy generation: that would fail a
            // concurrent thread/start admission and force a full retry.
            config_manager.discard_cached_loads();
            Self::clear_plugin_runtime_caches_and_spawn_refresh(
                thread_manager,
                config_manager.clone(),
            );
        })
    }

    fn on_effective_plugins_changed(&self) {
        Self::invalidate_effective_plugins_and_spawn_refresh(
            Arc::clone(&self.thread_manager),
            self.config_manager.clone(),
        );
    }

    pub(super) fn invalidate_effective_plugins_and_spawn_refresh(
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) {
        // Cache invalidation is part of mutation completion; loaded-session
        // user-layer/hooks and MCP publication share the best-effort refresh owner.
        // RPC-driven plugin mutations write config.toml, so they keep the policy fence.
        config_manager.invalidate_load_cache();
        Self::clear_plugin_runtime_caches_and_spawn_refresh(thread_manager, config_manager);
    }

    fn clear_plugin_runtime_caches_and_spawn_refresh(
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) {
        thread_manager.plugins_manager().clear_cache();
        thread_manager.skills_service().clear_cache();
        tokio::spawn(async move {
            if thread_manager.list_thread_ids().await.is_empty() {
                return;
            }
            crate::mcp_refresh::queue_best_effort_refresh(&thread_manager, &config_manager).await;
        });
    }

    fn clear_plugin_related_caches(&self) {
        self.config_manager.invalidate_load_cache();
        self.thread_manager.plugins_manager().clear_cache();
        self.thread_manager.skills_service().clear_cache();
    }

    async fn load_latest_config(
        &self,
        fallback_cwd: Option<PathBuf>,
    ) -> Result<Config, JSONRPCErrorError> {
        self.config_manager
            .load_latest_config(fallback_cwd)
            .await
            .map_config_load_error()
    }

    async fn load_marketplace_scopes(
        &self,
        roots: &[AbsolutePathBuf],
        global_config: &Config,
    ) -> (Vec<PluginMarketplaceScope>, Vec<MarketplaceLoadErrorInfo>) {
        if roots.is_empty() {
            return (
                vec![PluginMarketplaceScope {
                    config: global_config.plugins_config_input(),
                    roots: Vec::new(),
                }],
                Vec::new(),
            );
        }
        let mut scopes = Vec::new();
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for cwd in roots {
            // AbsolutePathBuf already normalizes request spellings. Do not
            // merge merely filesystem-equivalent paths: project layers use
            // the logical ancestry of each cwd.
            if !seen.insert(cwd) {
                continue;
            }
            match self.load_latest_config(Some(cwd.to_path_buf())).await {
                Ok(config) => scopes.push(PluginMarketplaceScope {
                    config: config.plugins_config_input(),
                    roots: vec![cwd.clone()],
                }),
                Err(err) => errors.push(MarketplaceLoadErrorInfo {
                    marketplace_path: cwd.clone(),
                    message: err.message,
                }),
            }
        }
        (scopes, errors)
    }

    async fn plugin_read_response(
        &self,
        params: PluginReadParams,
    ) -> Result<PluginReadResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginReadParams {
            marketplace_path,
            remote_marketplace_name,
            plugin_name,
        } = params;
        let read_source = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => Ok(marketplace_path),
            (None, Some(remote_marketplace_name)) => Err(remote_marketplace_name),
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/read requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = read_source.as_ref().ok().and_then(|marketplace_path| {
            marketplace_path.as_path().parent().map(Path::to_path_buf)
        });

        let config = self.load_latest_config(config_cwd).await?;
        let plugins_input = config.plugins_config_input();
        let auth = self.auth_manager.auth().await;
        plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::auth_mode));

        let mut plugin = match read_source {
            Ok(marketplace_path) => {
                let request = PluginReadRequest {
                    plugin_name,
                    marketplace_path,
                };
                let outcome = plugins_manager
                    .read_plugin_for_config(&plugins_input, &request)
                    .await
                    .map_err(|err| Self::marketplace_error(err, "read plugin details"))?;
                let share_context = load_share_context_for_source(&config, &outcome.plugin.source).await?;
                let sharing = async { match share_context {
                    Some(context) => {
                        let remote_plugin_service_config = RemotePluginServiceConfig::new(
                            config.chatgpt_base_url.clone(),
                            config.http_client_factory(),
                        );
                        match codex_core_plugins::remote::fetch_remote_plugin_share_context(
                            &remote_plugin_service_config,
                            auth.as_ref(),
                            &context.remote_plugin_id,
                        )
                        .await
                        {
                            Ok(Some(remote_share_context)) => {
                                if remote_share_context.share_principals.is_some() {
                                    Some(remote_plugin_share_context_to_info(remote_share_context))
                                } else {
                                    let remote_version = remote_share_context.remote_version;
                                    let remote_plugin_id = context.remote_plugin_id.clone();
                                    warn!(
                                        remote_plugin_id = %remote_plugin_id,
                                        "remote shared plugin detail did not include share principals; returning local share mapping context with remote version"
                                    );
                                    Some(PluginShareContext {
                                        remote_version,
                                        ..context
                                    })
                                }
                            }
                            Ok(None) => {
                                warn!(
                                    remote_plugin_id = %context.remote_plugin_id,
                                    "remote shared plugin detail did not include share context; returning local share mapping context"
                                );
                                Some(context)
                            }
                            Err(err) => {
                                warn!(
                                    remote_plugin_id = %context.remote_plugin_id,
                                    error = %err,
                                    "failed to hydrate local plugin share context; returning local share mapping context"
                                );
                                Some(context)
                            }
                        }
                    }
                    None => None,
                }};
                let apps = load_plugin_app_summaries(
                    &config,
                    &outcome.plugin.apps,
                    &outcome.plugin.app_category_by_id,
                );
                let (share_context, app_summaries) = tokio::join!(sharing, apps);
                let visible_skills = outcome
                    .plugin
                    .skills
                    .iter()
                    .filter(|skill| {
                        skill.matches_product_restriction_for_product(
                            self.thread_manager.session_source().restriction_product(),
                        )
                    });
                PluginDetail {
                    marketplace_name: outcome.marketplace_name,
                    marketplace_path: outcome.marketplace_path,
                    summary: PluginSummary {
                        id: outcome.plugin.id,
                        remote_plugin_id: None,
                        version: None,
                        local_version: outcome.plugin.local_version,
                        name: outcome.plugin.name,
                        share_context,
                        source: marketplace_plugin_source_to_info(outcome.plugin.source),
                        installed: outcome.plugin.installed,
                        enabled: outcome.plugin.enabled,
                        install_policy: outcome.plugin.policy.installation.into(),
                        install_policy_source: None,
                        auth_policy: outcome.plugin.policy.authentication.into(),
                        availability: PluginAvailability::Available,
                        interface: outcome.plugin.interface.map(local_plugin_interface_to_info),
                        keywords: outcome.plugin.keywords,
                    },
                    share_url: None,
                    description: outcome.plugin.description,
                    skills: plugin_skills_to_info(
                        visible_skills,
                        &outcome.plugin.disabled_skill_paths,
                    ),
                    hooks: outcome
                        .plugin
                        .hooks
                        .into_iter()
                        .map(|hook| codex_app_server_protocol_types::PluginHookSummary {
                            key: hook.key,
                            event_name: hook.event_name.into(),
                        })
                        .collect(),
                    apps: app_summaries,
                    app_templates: Vec::new(),
                    mcp_servers: outcome.plugin.mcp_server_names,
                }
            }
            Err(remote_marketplace_name) => {
                let remote_plugin_service_config = RemotePluginServiceConfig::new(
                    config.chatgpt_base_url.clone(),
                    config.http_client_factory(),
                );
                validate_remote_plugin_id(&plugin_name)?;
                let remote_detail = codex_core_plugins::remote::fetch_remote_plugin_detail(
                    &remote_plugin_service_config,
                    auth.as_ref(),
                    &remote_marketplace_name,
                    &plugin_name,
                )
                .await
                .map_err(|err| {
                    remote_plugin_catalog_error_to_jsonrpc(err, "read remote plugin details")
                })?;
                let plugin_apps = remote_detail
                    .app_ids
                    .iter()
                    .cloned()
                    .map(codex_plugin::AppConnectorId)
                    .collect::<Vec<_>>();
                let app_category_by_id = remote_detail
                    .app_manifest
                    .as_ref()
                    .map(plugin_app_category_by_id_from_value)
                    .unwrap_or_default();
                let app_summaries =
                    load_plugin_app_summaries(&config, &plugin_apps, &app_category_by_id).await;
                remote_plugin_detail_to_info(remote_detail, app_summaries)
            }
        };

        hydrate_remote_plugin_local_versions(
            config.codex_home.as_path(),
            vec![&mut plugin.summary],
        )
        .await?;
        Ok(PluginReadResponse { plugin })
    }

    async fn plugin_skill_read_response(
        &self,
        params: PluginSkillReadParams,
    ) -> Result<PluginSkillReadResponse, JSONRPCErrorError> {
        let PluginSkillReadParams {
            remote_marketplace_name,
            remote_plugin_id,
            skill_name,
        } = params;

        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        validate_remote_plugin_id(&remote_plugin_id)?;
        if skill_name.is_empty() {
            return Err(invalid_request(
                "invalid remote plugin skill name: cannot be empty",
            ));
        }

        let auth = self.auth_manager.auth().await;
        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
        let remote_skill_detail = codex_core_plugins::remote::fetch_remote_plugin_skill_detail(
            &remote_plugin_service_config,
            auth.as_ref(),
            &remote_marketplace_name,
            &remote_plugin_id,
            &skill_name,
        )
        .await
        .map_err(|err| {
            remote_plugin_catalog_error_to_jsonrpc(err, "read remote plugin skill details")
        })?;

        Ok(PluginSkillReadResponse {
            contents: remote_skill_detail.contents,
        })
    }

    fn marketplace_error(err: MarketplaceError, action: &str) -> JSONRPCErrorError {
        match err {
            MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::PluginNotFound { .. }
            | MarketplaceError::PluginNotAvailable { .. }
            | MarketplaceError::InvalidPlugin(_) => invalid_request(err.to_string()),
            MarketplaceError::Io { .. } => internal_error(format!("failed to {action}: {err}")),
        }
    }
}

async fn load_plugin_app_summaries(
    config: &Config,
    plugin_apps: &[codex_plugin::AppConnectorId],
    app_category_by_id: &HashMap<String, String>,
) -> Vec<AppSummary> {
    if plugin_apps.is_empty() {
        return Vec::new();
    }

    let connectors = match connectors::list_connector_directory(config, &[])
    .await
    {
        Ok(connectors) => connectors,
        Err(err) => {
            warn!("failed to load app metadata for plugin/read: {err:#}");
            connectors::list_cached_connector_directory(config, &[])
                .await
                .unwrap_or_default()
        }
    };

    let plugin_connectors = connectors::connectors_for_plugin_apps(connectors, plugin_apps);
    let app_category_by_id = app_category_by_id
        .iter()
        .filter_map(|(id, category)| {
            codex_connectors::canonical_connector_id(id).map(|id| (id, category))
        })
        .collect::<HashMap<_, _>>();

    plugin_connectors
        .into_iter()
        .map(|connector| {
            let category = app_category_by_id
                .get(connector.id.as_str())
                .map(|category| (*category).clone())
                .or_else(|| connector.category());
            AppSummary {
                id: connector.id,
                name: connector.name,
                description: connector.description,
                install_url: connector.install_url,
                category,
            }
        })
        .collect()
}

fn plugin_app_category_by_id_from_value(value: &serde_json::Value) -> HashMap<String, String> {
    codex_core_plugins::loader::plugin_app_declarations_from_value(value)
        .into_iter()
        .filter_map(|app| {
            let id = codex_connectors::canonical_connector_id(&app.connector_id.0)?.to_string();
            app.category.map(|category| (id, category))
        })
        .collect()
}

fn remote_plugin_summary_to_info(summary: RemoteCatalogPluginSummary) -> PluginSummary {
    PluginSummary {
        id: summary.id,
        remote_plugin_id: Some(summary.remote_plugin_id),
        version: summary.version,
        local_version: summary.local_version,
        name: summary.name,
        share_context: summary
            .share_context
            .map(remote_plugin_share_context_to_info),
        source: PluginSource::Remote,
        installed: summary.installed,
        enabled: summary.enabled,
        install_policy: summary.install_policy,
        install_policy_source: summary.install_policy_source,
        auth_policy: summary.auth_policy,
        availability: summary.availability,
        interface: summary.interface,
        keywords: summary.keywords,
    }
}

fn remote_plugin_share_context_to_info(
    context: RemoteCatalogPluginShareContext,
) -> PluginShareContext {
    PluginShareContext {
        remote_plugin_id: context.remote_plugin_id,
        remote_version: context.remote_version,
        discoverability: Some(remote_plugin_share_discoverability_to_info(
            context.discoverability,
        )),
        share_url: context.share_url,
        creator_account_user_id: context.creator_account_user_id,
        creator_name: context.creator_name,
        share_principals: context.share_principals.map(|principals| {
            principals
                .into_iter()
                .map(plugin_share_principal_from_remote)
                .collect()
        }),
    }
}

fn remote_plugin_share_discoverability_to_info(
    discoverability: codex_core_plugins::remote::RemotePluginShareDiscoverability,
) -> PluginShareDiscoverability {
    match discoverability {
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Listed => {
            PluginShareDiscoverability::Listed
        }
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Unlisted => {
            PluginShareDiscoverability::Unlisted
        }
        codex_core_plugins::remote::RemotePluginShareDiscoverability::Private => {
            PluginShareDiscoverability::Private
        }
    }
}

fn remote_plugin_detail_to_info(
    detail: RemoteCatalogPluginDetail,
    apps: Vec<AppSummary>,
) -> PluginDetail {
    let app_templates = detail
        .app_templates
        .into_iter()
        .map(|template| AppTemplateSummary {
            template_id: template.template_id,
            name: template.name,
            description: template.description,
            category: template.category,
            canonical_connector_id: template.canonical_connector_id,
            logo_url: template.logo_url,
            logo_url_dark: template.logo_url_dark,
            materialized_app_ids: template.materialized_app_ids,
            reason: template.reason.map(|reason| match reason {
                RemoteAppTemplateUnavailableReason::NotConfiguredForWorkspace => {
                    AppTemplateUnavailableReason::NotConfiguredForWorkspace
                }
                RemoteAppTemplateUnavailableReason::NoActiveWorkspace => {
                    AppTemplateUnavailableReason::NoActiveWorkspace
                }
            }),
        })
        .collect();

    PluginDetail {
        marketplace_name: detail.marketplace_name,
        marketplace_path: None,
        summary: remote_plugin_summary_to_info(detail.summary),
        share_url: detail.share_url,
        description: detail.description,
        skills: detail
            .skills
            .into_iter()
            .map(|skill| SkillSummary {
                name: skill.name,
                description: skill.description,
                short_description: skill.short_description,
                interface: skill.interface,
                path: None,
                enabled: skill.enabled,
            })
            .collect(),
        hooks: Vec::new(),
        apps,
        app_templates,
        mcp_servers: detail.mcp_servers,
    }
}

fn remote_plugin_catalog_error_to_jsonrpc(
    err: RemotePluginCatalogError,
    context: &str,
) -> JSONRPCErrorError {
    remote_plugin_catalog_error_ref_to_jsonrpc(&err, context)
}

fn remote_plugin_catalog_error_ref_to_jsonrpc(
    err: &RemotePluginCatalogError,
    context: &str,
) -> JSONRPCErrorError {
    let message = format!("{context}: {err}");
    let data = err.error_data();
    let mut error = match data.reason {
        PluginRemoteErrorReason::AuthenticationRequired

        | PluginRemoteErrorReason::AccessDenied
        | PluginRemoteErrorReason::NotFound
        | PluginRemoteErrorReason::InvalidRequest => invalid_request(message),
        PluginRemoteErrorReason::Transient
        | PluginRemoteErrorReason::InvalidResponse
        | PluginRemoteErrorReason::Internal => internal_error(message),
    };
    match serde_json::to_value(data) {
        Ok(data) => error.data = Some(data),
        Err(err) => warn!("failed to serialize remote plugin error data: {err}"),
    }
    error
}
