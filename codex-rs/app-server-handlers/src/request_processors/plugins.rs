use super::config_errors::ConfigLoadResultExt;
use super::AbsolutePathBuf;
use super::AnalyticsEventsClient;
use super::AppInfo;
use super::AppSummary;
use super::AppTemplateSummary;
use super::AppTemplateUnavailableReason;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::Config;
use super::ConfigManager;
use super::CorePluginInstallError;
use super::CorePluginUninstallError;
use super::Feature;
use super::HashMap;
use super::HashSet;
use super::JSONRPCErrorError;
use super::MarketplaceError;
use super::MarketplaceInterface;
use super::MarketplacePluginSource;
use super::McpServerOauthLoginCompletedNotification;
use super::OutgoingMessageSender;
use super::Path;
use super::PathBuf;
use super::PluginDetail;
use super::PluginInstallParams;
use super::PluginInstallRequest;
use super::PluginInstallResponse;
use super::PluginInstalledParams;
use super::PluginInstalledResponse;
use super::PluginInterface;
use super::PluginListMarketplaceKind;
use super::PluginListParams;
use super::PluginListResponse;
use super::PluginManifestInterface;
use super::PluginMarketplaceEntry;
use super::PluginReadParams;
use super::PluginReadRequest;
use super::PluginReadResponse;
use super::PluginShareCheckoutParams;
use super::PluginShareCheckoutResponse;
use super::PluginShareContext;
use super::PluginShareDeleteParams;
use super::PluginShareDeleteResponse;
use super::PluginShareDiscoverability;
use super::PluginShareListItem;
use super::PluginShareListParams;
use super::PluginShareListResponse;
use super::PluginSharePrincipal;
use super::PluginSharePrincipalType;
use super::PluginShareSaveParams;
use super::PluginShareSaveResponse;
use super::PluginShareTarget;
use super::PluginShareUpdateDiscoverability;
use super::PluginShareUpdateTargetsParams;
use super::PluginShareUpdateTargetsResponse;
use super::PluginSkillReadParams;
use super::PluginSkillReadResponse;
use super::PluginSource;
use super::PluginSummary;
use super::PluginUninstallParams;
use super::PluginUninstallResponse;
use super::RemoteCatalogPluginDetail;
use super::RemoteCatalogPluginShareContext;
use super::RemoteCatalogPluginShareSummary;
use super::RemoteCatalogPluginSummary;
use super::RemoteMarketplace;
use super::RemoteMarketplaceSource;
use super::RemotePluginCatalogError;
use super::RemotePluginServiceConfig;
use super::Result;
use super::ServerNotification;
use super::SkillSummary;
use super::ThreadManager;
use super::connectors;
use super::load_plugin_apps;
use super::load_plugin_mcp_servers;
use super::resolve_oauth_scopes;
use super::warn;
use super::workspace_codex_plugins_enabled;
use super::workspace_settings;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_analytics::PluginInstallSource;
use codex_app_server_protocol_types::MarketplaceLoadErrorInfo;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_app_server_protocol_types::PluginRemoteErrorReason;
use codex_app_server_protocol_types::PluginSharePrincipalRole;
use codex_app_server_protocol_types::PluginShareTargetRole;
use codex_app_server_protocol_types::RemoteMarketplaceLoadErrorInfo;
use codex_config::types::McpServerConfig;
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
use codex_core_plugins::remote::RemoteAppTemplateUnavailableReason;
use codex_core_plugins::remote::RemoteMarketplaceLoadFailure;
use codex_core_plugins::remote::is_valid_remote_plugin_id;
use codex_core_plugins::remote::validate_remote_plugin_id;
use codex_core_plugins::remote_bundle::RemotePluginBundleInstallError;
use codex_mcp::McpOAuthLoginSupport;
use codex_mcp::oauth_login_support_with_http_client;
use codex_mcp::should_retry_without_scopes;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use codex_protocol::auth::AuthMode as DomainAuthMode;
use codex_rmcp_client::perform_oauth_login_silent_with_http_client;
use futures::StreamExt;

const PLUGIN_OAUTH_DISCOVERY_CONCURRENCY: usize = 8;
/// Serializes plugin MCP OAuth logins that share the configured callback port.

async fn join_plugin_listing_reads<L, R, E>(
    local: impl std::future::Future<Output = Result<L, E>>,
    remote: impl std::future::Future<Output = Result<R, E>>,
) -> Result<(L, R), E> {
    // A local failure remains prompt and authoritative. A remote error must
    // wait for local success, but its I/O can run while local work is pending.
    let (local, remote) = tokio::try_join!(local, async { Ok::<_, E>(remote.await) })?;
    Ok((local, remote?))
}

#[derive(Clone)]
pub(crate) struct PluginRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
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

fn remote_installed_plugin_visible_marketplaces(config: &Config) -> Vec<&'static str> {
    let mut marketplaces = Vec::new();
    if !config.features.enabled(Feature::Plugins) {
        return marketplaces;
    }
    if config.features.enabled(Feature::RemotePlugin) {
        marketplaces.push(REMOTE_GLOBAL_MARKETPLACE_NAME);
        marketplaces.push(REMOTE_CREATED_BY_ME_MARKETPLACE_NAME);
    }
    marketplaces.push(REMOTE_WORKSPACE_MARKETPLACE_NAME);
    if config.features.enabled(Feature::PluginSharing) {
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME);
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME);
        marketplaces.push(REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME);
    }
    marketplaces
}

fn filter_openai_curated_installed_conflicts(
    marketplaces: &mut Vec<PluginMarketplaceEntry>,
    prefer_remote_curated_conflicts: bool,
) {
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
        if prefer_remote_curated_conflicts {
            if !is_openai_curated_marketplace_name(&marketplace.name) {
                continue;
            }
        } else if marketplace.name != REMOTE_GLOBAL_MARKETPLACE_NAME {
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
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            analytics_events_client,
            config_manager,
            workspace_settings_cache,
        }
    }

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

    async fn plugin_list_response(
        &self,
        params: PluginListParams,
    ) -> Result<PluginListResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let PluginListParams {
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
        let global_plugins_enabled = config.features.enabled(Feature::Plugins);
        let include_vertical = global_plugins_enabled
            && marketplace_kinds.contains(&PluginListMarketplaceKind::Vertical);
        let empty_response = || PluginListResponse {
            marketplaces: Vec::new(),
            marketplace_load_errors: Vec::new(),
            remote_marketplace_load_errors: Vec::new(),
            featured_plugin_ids: Vec::new(),
        };
        if !global_plugins_enabled && !scopes.iter().any(|scope| scope.config.plugins_enabled)
            && scope_load_errors.is_empty() {
            return Ok(empty_response());
        }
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
        let auth_mode = auth.as_ref().map(CodexAuth::api_auth_mode);
        plugins_manager.set_auth_mode(auth_mode);
        let plugins_input = config.plugins_config_input();
        let include_shared_with_me = global_plugins_enabled &&
            marketplace_kinds.contains(&PluginListMarketplaceKind::SharedWithMe);
        let include_created_by_me_remote = global_plugins_enabled && marketplace_kinds
            .contains(&PluginListMarketplaceKind::CreatedByMeRemote)
            && config.features.enabled(Feature::RemotePlugin);
        let include_global_remote = global_plugins_enabled
            && (!explicit_marketplace_kinds || include_vertical)
            && config.features.enabled(Feature::RemotePlugin);
        let use_remote_global_catalog =
            include_global_remote && auth_mode.is_some_and(DomainAuthMode::uses_codex_backend);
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
            // Vertical uses the normal Global catalog when enabled and supported. Otherwise
            // keep the legacy collection, including its auth preflight for explicit requests.
            if include_vertical && !use_remote_global_catalog {
                match codex_core_plugins::remote::fetch_openai_curated_remote_collection_marketplace(
                    &remote_plugin_service_config,
                    auth.as_ref(),
                )
                .await
                {
                    Ok(Some(remote_marketplace)) => {
                        successful_sources += 1;
                        data.push(remote_marketplace_to_info(remote_marketplace));
                    }
                    Ok(None) => successful_sources += 1,
                    Err(RemotePluginCatalogError::UnsupportedAuthMode) => {}
                    Err(RemotePluginCatalogError::AuthRequired) if !explicit_marketplace_kinds => {}
                    Err(error) => failures.push((
                        "list OpenAI Curated remote plugin catalog",
                        RemoteMarketplaceLoadFailure {
                            marketplace_names: &[REMOTE_GLOBAL_MARKETPLACE_NAME],
                            error: Arc::new(error),
                        },
                    )),
                }
            }

            let mut remote_sources = Vec::new();
            if use_remote_global_catalog {
                remote_sources.push(RemoteMarketplaceSource::Global);
            }
            if include_created_by_me_remote {
                remote_sources.push(RemoteMarketplaceSource::CreatedByMeRemote);
            }
            if global_plugins_enabled && marketplace_kinds.contains(&PluginListMarketplaceKind::WorkspaceDirectory) {
                remote_sources.push(RemoteMarketplaceSource::WorkspaceDirectory);
            }
            if include_shared_with_me && config.features.enabled(Feature::PluginSharing) {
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
                    Err(RemotePluginCatalogError::AuthRequired | RemotePluginCatalogError::UnsupportedAuthMode) => {}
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
                warn!(%error, "plugin list background registration worker failed");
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
                    warn!(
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
        if !config.features.enabled(Feature::Plugins)
            && !scopes.iter().any(|scope| scope.config.plugins_enabled)
            && scope_load_errors.is_empty() {
            return Ok(empty_response());
        }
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
        plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::api_auth_mode));

        let plugins_input = config.plugins_config_input();
        let remote_installed_plugin_visible_marketplaces =
            remote_installed_plugin_visible_marketplaces(&config);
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
            warn!(%error, "installed plugin list registration worker failed");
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
                    &remote_installed_plugin_visible_marketplaces,
                    auth.as_ref(),
                ).await)
            },
        ).await?;
        marketplace_load_errors.extend(scope_load_errors);
        data.extend(remote);
        filter_openai_curated_installed_conflicts(
            &mut data,
            config.features.enabled(Feature::RemotePlugin),
        );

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
        if !plugins_input.plugins_enabled || visible_marketplaces.is_empty() {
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
                | RemotePluginCatalogError::UnsupportedAuthMode,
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
        plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::api_auth_mode));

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
                if !config.features.enabled(Feature::Plugins) {
                    return Err(invalid_request(format!(
                        "remote plugin read is not enabled for marketplace {remote_marketplace_name}"
                    )));
                }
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
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request(format!(
                "remote plugin skill read is not enabled for marketplace {remote_marketplace_name}"
            )));
        }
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

    async fn plugin_share_save_response(
        &self,
        params: PluginShareSaveParams,
    ) -> Result<PluginShareSaveResponse, JSONRPCErrorError> {
        let (config, auth) = self.load_plugin_share_config_and_auth().await?;
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareSaveParams {
            plugin_path,
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        if let Some(remote_plugin_id) = remote_plugin_id.as_ref()
            && (remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(remote_plugin_id))
        {
            return Err(invalid_request("invalid remote plugin id"));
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

        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareUpdateTargetsParams {
            remote_plugin_id,
            discoverability,
            share_targets,
        } = params;
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }
        let share_targets = normalize_client_plugin_share_targets(share_targets)?;

        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
        if !config.features.enabled(Feature::PluginSharing) {
            return Err(invalid_request("plugin sharing is disabled"));
        }
        let PluginShareCheckoutParams { remote_plugin_id } = params;
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }

        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
        if remote_plugin_id.is_empty() || !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(invalid_request("invalid remote plugin id"));
        }

        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request("plugin sharing is not enabled"));
        }
        let auth = self.auth_manager.auth().await;
        Ok((config, auth))
    }

    async fn plugin_install_response(
        &self,
        params: PluginInstallParams,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        // This begins before config loading, which can itself wait on the
        // writer lock. Publication-only probes cannot prove this admission.
        let observation = codex_protocol::timing::client_probe::instance();
        if observation != 0 {
            codex_protocol::timing::client_probe::record(720, observation, 0, 0, 0, [0; 4]);
        }
        let PluginInstallParams {
            marketplace_path,
            remote_marketplace_name,
            plugin_name,
        } = params;
        let marketplace_path = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => marketplace_path,
            (None, Some(remote_marketplace_name)) => {
                return self
                    .remote_plugin_install_response(remote_marketplace_name, plugin_name)
                    .await;
            }
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/install requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = marketplace_path.as_path().parent().map(Path::to_path_buf);
        let config = self.load_latest_config(config_cwd.clone()).await?;
        let auth = self.auth_manager.auth().await;

        if !workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await
        {
            return Err(invalid_request(
                "Codex plugins are disabled for this workspace",
            ));
        }

        let plugins_manager = self.thread_manager.plugins_manager();
        let marketplace_display = marketplace_path.display().to_string();
        let plugin_name_for_log = plugin_name.clone();
        let request = PluginInstallRequest {
            plugin_name,
            marketplace_path,
        };

        let result = match plugins_manager
            .install_plugin(&config.config_layer_stack, request)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    marketplace = %marketplace_display,
                    plugin_name = %plugin_name_for_log,
                    "failed to install plugin: {err}"
                );
                return Err(Self::plugin_install_error(err));
            }
        };
        self.on_effective_plugins_changed();
        let config = match self.load_latest_config(config_cwd).await {
            Ok(config) => config,
            Err(err) => {
                warn!(
                    "failed to reload config after plugin install, using current config: {err:?}"
                );
                config
            }
        };

        let plugin_mcp_servers = load_plugin_mcp_servers(
            result.installed_path.as_path(),
            auth.as_ref().map(CodexAuth::auth_mode),
        )
        .await;
        if !plugin_mcp_servers.is_empty() {
            self.start_plugin_mcp_oauth_logins(&config, plugin_mcp_servers);
        }

        let plugin_app_declarations = load_plugin_apps(result.installed_path.as_path()).await;
        let plugin_apps =
            codex_plugin::app_connector_ids_from_declarations(&plugin_app_declarations);
        let apps_needing_auth = self
            .plugin_apps_needing_auth_for_install(
                &config,
                auth.as_ref().is_some_and(CodexAuth::is_chatgpt_auth),
                &result.plugin_id.as_key(),
                &plugin_apps,
            )
            .await;

        if observation != 0 {
            codex_protocol::timing::client_probe::record(721, observation, 0, 0, 0, [0; 4]);
        }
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
        if self.auth_manager.auth().await.is_some() {
            self.auth_manager
                .with_usable_auth(auth_epoch, |auth, _, _| auth.clone())
                .map(Some)
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        invalid_request("authentication changed; retry the plugin request")
                    } else {
                        internal_error(error.to_string())
                    }
                })
        } else {
            self.auth_manager
                .with_policy_auth_epoch(auth_epoch, || None)
                .map_err(|_| invalid_request("authentication changed; retry the plugin request"))
        }
    }

    async fn remote_plugin_install_response(
        &self,
        remote_marketplace_name: String,
        remote_plugin_id: String,
    ) -> Result<PluginInstallResponse, JSONRPCErrorError> {
        let auth_epoch = self.auth_manager.with_policy_identity(|identity| identity.current_epoch)
            .map_err(|error| internal_error(error.to_string()))?;
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request(format!(
                "remote plugin install is not enabled for marketplace {remote_marketplace_name}"
            )));
        }
        validate_remote_plugin_id(&remote_plugin_id)?;

        let auth = self.remote_plugin_mutation_auth(auth_epoch).await?;
        if !workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        ).await {
            return Err(invalid_request("Codex plugins are disabled for this workspace"));
        }
        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
        let remote_detail =
            codex_core_plugins::remote::fetch_remote_plugin_detail_with_download_urls(
                &remote_plugin_service_config,
                auth.as_ref(),
                &remote_marketplace_name,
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
                internal_error(format!(
                    "failed to acquire remote plugin cache mutation: {error}"
                ))
            })?;
        let validated_bundle = codex_core_plugins::remote_bundle::validate_remote_plugin_bundle(
            &remote_plugin_id,
            &actual_remote_marketplace_name,
            &remote_plugin_name,
            remote_detail.release_version.as_deref(),
            remote_detail.bundle_download_url.as_deref(),
            remote_detail.app_manifest.clone(),
        )
        .map_err(|err| {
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
        })?;

        let result = codex_core_plugins::remote_bundle::download_and_install_remote_plugin_bundle(
            config.codex_home.to_path_buf(),
            validated_bundle,
            remote_plugin_service_config.http_clients(),
        )
        .await
        .map_err(|err| {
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
        })?;

        // Cache first so a backend install cannot succeed when local materialization fails.
        // If this backend call fails, the cache entry is harmless because remote installed state
        // is still backend-gated.
        let install_result = codex_core_plugins::remote::install_remote_plugin(
            &remote_plugin_service_config,
            auth.as_ref(),
            &actual_remote_marketplace_name,
            &remote_plugin_id,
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
            if identity.current_epoch != auth_epoch { return; }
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

        let plugin_mcp_servers = load_plugin_mcp_servers(
            result.installed_path.as_path(),
            auth.as_ref().map(CodexAuth::auth_mode),
        )
        .await;
        if !plugin_mcp_servers.is_empty() {
            self.start_plugin_mcp_oauth_logins(&config, plugin_mcp_servers);
        }

        let is_chatgpt_auth = auth.as_ref().is_some_and(CodexAuth::is_chatgpt_auth);
        let apps_needing_auth = if let Some(app_ids_needing_auth) =
            install_result.app_ids_needing_auth
        {
            if app_ids_needing_auth.is_empty()
                || !config.features.apps_enabled_for_auth(is_chatgpt_auth)
            {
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
                let all_connectors = connectors::list_cached_all_connectors(&config, &[])
                    .await
                    .unwrap_or_default();
                // This helper already supplies summaries (including install URLs)
                // for authoritative IDs missing from the cached directory.
                connectors::connectors_for_plugin_apps(all_connectors, &plugin_apps)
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
        } else {
            let plugin_app_declarations = load_plugin_apps(result.installed_path.as_path()).await;
            let plugin_apps =
                codex_plugin::app_connector_ids_from_declarations(&plugin_app_declarations);
            self.plugin_apps_needing_auth_for_install(
                &config,
                is_chatgpt_auth,
                &result.plugin_id.as_key(),
                &plugin_apps,
            )
            .await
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
        tracing::warn!(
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
            PluginInstallSource::Manual,
            error_type.to_string(),
        );
    }

    async fn plugin_apps_needing_auth_for_install(
        &self,
        config: &Config,
        is_chatgpt_auth: bool,
        plugin_id: &str,
        plugin_apps: &[codex_plugin::AppConnectorId],
    ) -> Vec<AppSummary> {
        if plugin_apps.is_empty() || !config.features.apps_enabled_for_auth(is_chatgpt_auth) {
            return Vec::new();
        }

        let environment_manager = self.thread_manager.environment_manager();
        let mcp_manager = self.thread_manager.mcp_manager();
        let (all_connectors_result, accessible_connectors_result) = tokio::join!(
            connectors::list_all_connectors_with_options(config, /*force_refetch*/ false, &[]),
            connectors::list_accessible_connectors_from_mcp_tools_with_mcp_manager(
                config,
                /*force_refetch*/ true,
                Arc::clone(&environment_manager),
                Arc::clone(&mcp_manager),
            ),
        );

        // Preserve diagnostics, but do not load response-only fallbacks when
        // accessibility has already established that the result must be empty.
        if let Err(err) = &all_connectors_result {
            warn!(plugin = plugin_id, "failed to load app metadata after plugin install: {err:#}");
        }
        let accessible_connectors = match accessible_connectors_result {
            Ok(status) if status.codex_apps_ready => status.connectors,
            result => {
                if let Err(err) = result {
                    warn!(plugin = plugin_id, "failed to load accessible apps after plugin install: {err:#}");
                }
                warn!(plugin = plugin_id, "codex_apps MCP not ready after plugin install; skipping appsNeedingAuth check");
                return Vec::new();
            }
        };
        let all_connectors = match all_connectors_result {
            Ok(connectors) => connectors,
            Err(_) => {
                connectors::list_cached_all_connectors(config, &[])
                    .await
                    .unwrap_or_default()
            }
        };
        let all_connectors = connectors::connectors_for_plugin_apps(all_connectors, plugin_apps);
        plugin_apps_needing_auth(
            &all_connectors,
            &accessible_connectors,
            plugin_apps,
        )
    }

    fn start_plugin_mcp_oauth_logins(
        &self,
        config: &Config,
        plugin_mcp_servers: HashMap<String, McpServerConfig>,
    ) {
        // Own discovery as well as login after the install commits. Neither
        // stage is part of the install acknowledgement's result contract.
        let processor = self.clone();
        let config = config.clone();
        tokio::spawn(async move {
            processor.run_plugin_mcp_oauth_logins(config, plugin_mcp_servers).await;
        });
    }

    async fn run_plugin_mcp_oauth_logins(
        &self,
        config: Config,
        plugin_mcp_servers: HashMap<String, McpServerConfig>,
    ) {
        let runtime_context = codex_mcp::McpRuntimeContext::new(
            self.thread_manager.environment_manager(),
            config.cwd.to_path_buf(),
        );
        let discoveries = futures::stream::iter(plugin_mcp_servers)
            .map(|(name, server)| {
                let http_client = runtime_context.resolve_http_client(&name, &server);
                async move {
                    let http_client = match http_client {
                        Ok(http_client) => http_client,
                        Err(err) => {
                            warn!("failed to resolve plugin MCP OAuth runtime for {name}: {err}");
                            return None;
                        }
                    };
                    let support = oauth_login_support_with_http_client(
                        &server.transport, Arc::clone(&http_client),
                    ).await;
                    Some((name, server, support, http_client))
                }
            })
            .buffer_unordered(PLUGIN_OAUTH_DISCOVERY_CONCURRENCY);
        tokio::pin!(discoveries);
        while let Some(discovery) = discoveries.next().await {
            let Some((name, server, support, http_client)) = discovery else { continue };
            let oauth_config = match support {
                McpOAuthLoginSupport::Supported(config) => config,
                McpOAuthLoginSupport::Unsupported => continue,
                McpOAuthLoginSupport::Unknown(err) => {
                    warn!(
                        "MCP server may or may not require login for plugin install {name}: {err}"
                    );
                    continue;
                }
            };

            let resolved_scopes = resolve_oauth_scopes(
                /*explicit_scopes*/ None,
                server.scopes.clone(),
                oauth_config.discovered_scopes.clone(),
            );

            let store_mode = config.mcp_oauth_credentials_store_mode;
            let keyring_backend_kind = config.auth_keyring_backend_kind();
            let callback_port = config.mcp_oauth_callback_port;
            let callback_url = config.mcp_oauth_callback_url.clone();
            let codex_home = config.codex_home.clone();
            let outgoing = Arc::clone(&self.outgoing);
            let notification_name = name.clone();

            tokio::spawn(async move {
                let oauth_client_id = server.oauth_client_id();
                let first_attempt = perform_oauth_login_silent_with_http_client(
                    &codex_home,
                    &name,
                    &oauth_config.url,
                    store_mode,
                    keyring_backend_kind,
                    oauth_config.http_headers.clone(),
                    oauth_config.env_http_headers.clone(),
                    &resolved_scopes.scopes,
                    oauth_client_id,
                    server.oauth_resource.as_deref(),
                    callback_port,
                    callback_url.as_deref(),
                    Arc::clone(&http_client),
                )
                .await;

                let final_result = match first_attempt {
                    Err(err) if should_retry_without_scopes(&resolved_scopes, &err) => {
                        perform_oauth_login_silent_with_http_client(
                            &codex_home,
                            &name,
                            &oauth_config.url,
                            store_mode,
                            keyring_backend_kind,
                            oauth_config.http_headers,
                            oauth_config.env_http_headers,
                            &[],
                            oauth_client_id,
                            server.oauth_resource.as_deref(),
                            callback_port,
                            callback_url.as_deref(),
                            http_client,
                        )
                        .await
                    }
                    result => result,
                };

                let (success, error) = match final_result {
                    Ok(()) => (true, None),
                    Err(err) => (false, Some(err.to_string())),
                };

                let notification = ServerNotification::McpServerOauthLoginCompleted(
                    McpServerOauthLoginCompletedNotification {
                        name: notification_name,
                        login_id: None,
                        thread_id: None,
                        success,
                        error,
                    },
                );
                outgoing.send_server_notification(notification).await;
            });
        }
    }

    async fn plugin_uninstall_response(
        &self,
        params: PluginUninstallParams,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let PluginUninstallParams { plugin_id } = params;
        if codex_plugin::PluginId::parse(&plugin_id).is_err()
            && !is_valid_remote_plugin_id(&plugin_id)
        {
            return Err(invalid_request("invalid remote plugin id"));
        }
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
                internal_error(format!("failed to install plugin: {err}"))
            }
            CorePluginInstallError::Store(err) => {
                internal_error(format!("failed to install plugin: {err}"))
            }
        }
    }

    fn plugin_uninstall_error(err: CorePluginUninstallError) -> JSONRPCErrorError {
        if err.is_invalid_request() {
            return invalid_request(err.to_string());
        }

        match err {
            CorePluginUninstallError::Config(err) => {
                internal_error(format!("failed to clear plugin config: {err}"))
            }
            CorePluginUninstallError::Join(err) => {
                internal_error(format!("failed to uninstall plugin: {err}"))
            }
            CorePluginUninstallError::Store(err) => {
                internal_error(format!("failed to uninstall plugin: {err}"))
            }
            CorePluginUninstallError::InvalidPluginId(_) => {
                unreachable!("invalid plugin ids are handled above");
            }
        }
    }

    fn marketplace_error(err: MarketplaceError, action: &str) -> JSONRPCErrorError {
        match err {
            MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::PluginNotFound { .. }
            | MarketplaceError::PluginNotAvailable { .. }
            | MarketplaceError::PluginsDisabled
            | MarketplaceError::InvalidPlugin(_) => invalid_request(err.to_string()),
            MarketplaceError::Io { .. } => internal_error(format!("failed to {action}: {err}")),
        }
    }

    async fn remote_plugin_uninstall_response(
        &self,
        plugin_id: String,
    ) -> Result<PluginUninstallResponse, JSONRPCErrorError> {
        let auth_epoch = self.auth_manager.with_policy_identity(|identity| identity.current_epoch)
            .map_err(|error| internal_error(error.to_string()))?;
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        if !config.features.enabled(Feature::Plugins) {
            return Err(invalid_request("remote plugin uninstall is not enabled"));
        }
        validate_remote_plugin_id(&plugin_id)?;

        let auth = self.remote_plugin_mutation_auth(auth_epoch).await?;
        let remote_plugin_service_config = RemotePluginServiceConfig::new(
            config.chatgpt_base_url.clone(),
            config.http_client_factory(),
        );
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
                    if identity.current_epoch != auth_epoch {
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
                warn!(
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

async fn load_plugin_app_summaries(
    config: &Config,
    plugin_apps: &[codex_plugin::AppConnectorId],
    app_category_by_id: &HashMap<String, String>,
) -> Vec<AppSummary> {
    if plugin_apps.is_empty() {
        return Vec::new();
    }

    let connectors = match connectors::list_all_connectors_with_options(
        config,
        /*force_refetch*/ false,
        &[],
    )
    .await
    {
        Ok(connectors) => connectors,
        Err(err) => {
            warn!("failed to load app metadata for plugin/read: {err:#}");
            connectors::list_cached_all_connectors(config, &[])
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

fn plugin_apps_needing_auth(
    all_connectors: &[AppInfo],
    accessible_connectors: &[AppInfo],
    plugin_apps: &[codex_plugin::AppConnectorId],
) -> Vec<AppSummary> {
    let accessible_ids = accessible_connectors
        .iter()
        .filter_map(|connector| codex_connectors::canonical_connector_id(&connector.id))
        .collect::<HashSet<_>>();
    let plugin_app_ids = plugin_apps
        .iter()
        .filter_map(|connector_id| codex_connectors::canonical_connector_id(&connector_id.0))
        .collect::<HashSet<_>>();

    all_connectors
        .iter()
        .filter(|connector| {
            codex_connectors::canonical_connector_id(&connector.id).is_some_and(|id| {
                plugin_app_ids.contains(id) && !accessible_ids.contains(id)
            })
        })
        .cloned()
        .map(|connector| {
            let category = connector.category();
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
    warn!(marketplace = name, %error, "failed to load remote marketplace");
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
        | PluginRemoteErrorReason::UnsupportedAuthMode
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

fn remote_plugin_bundle_install_error_to_jsonrpc(
    err: codex_core_plugins::remote_bundle::RemotePluginBundleInstallError,
) -> JSONRPCErrorError {
    internal_error(format!("install remote plugin bundle: {err}"))
}

