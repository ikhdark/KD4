//! The plugin processor: plugin/read plus the refresh after plugins change.

mod install;
mod listing;
mod local_projection;
mod remote_projection;
mod sharing;

use super::AbsolutePathBuf;
use super::AnalyticsEventsClient;
use super::AppSummary;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::Config;
use super::ConfigManager;
use super::ConnectionId;
use super::HashMap;
use super::HashSet;
use super::JSONRPCErrorError;
use super::MarketplaceError;
use super::OutgoingMessageSender;
use super::Path;
use super::PluginDetail;
use super::PluginReadParams;
use super::PluginReadRequest;
use super::PluginReadResponse;
use super::PluginShareContext;
use super::PluginSource;
use super::PluginSummary;
use super::RemotePluginServiceConfig;
use super::Result;
use super::ServerNotification;
use super::ThreadManager;
use super::connectors;
use super::load_latest_config;
use super::warn;
use super::workspace_settings;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use codex_app_server_protocol_types::MarketplaceLoadErrorInfo;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::WarningNotification;
use codex_core_plugins::PluginMarketplaceScope;
use codex_core_plugins::remote::validate_remote_plugin_id;
use codex_plugin::PluginId;
use local_projection::local_plugin_interface_to_info;
use local_projection::marketplace_plugin_source_to_info;
use remote_projection::plugin_share_principal_from_remote;
use remote_projection::remote_plugin_catalog_error_ref_to_jsonrpc;
use remote_projection::remote_plugin_catalog_error_to_jsonrpc;
use remote_projection::remote_plugin_detail_to_info;
use remote_projection::remote_plugin_share_context_to_info;
use remote_projection::remote_plugin_share_discoverability_to_info;
use remote_projection::remote_plugin_summary_to_info;
use sharing::load_share_context_for_source;
use sharing::load_shared_plugin_ids_by_local_path;
use sharing::share_context_for_source;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

fn plugin_service_config(config: &Config) -> RemotePluginServiceConfig {
    RemotePluginServiceConfig::new(config.chatgpt_base_url.clone())
}

#[derive(Clone)]
pub(crate) struct PluginRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    analytics_events_client: AnalyticsEventsClient,
    config_manager: ConfigManager,
    workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    outgoing: Arc<OutgoingMessageSender>,
    /// The load problems that were last shown for each plugin.
    shown_capability_warnings: Arc<std::sync::Mutex<HashMap<String, Vec<String>>>>,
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

impl PluginRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        analytics_events_client: AnalyticsEventsClient,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
        outgoing: Arc<OutgoingMessageSender>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            analytics_events_client,
            config_manager,
            workspace_settings_cache,
            outgoing,
            shown_capability_warnings: Arc::default(),
        }
    }

    pub(crate) async fn plugin_read(
        &self,
        connection_id: ConnectionId,
        params: PluginReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let response = self.plugin_read_response(params).await?;
        self.show_capability_warnings(connection_id, &response).await;
        Ok(Some(response.into()))
    }

    /// A plugin page only shows a shorter list when hooks, apps or MCP entries
    /// did not load. Say it once, and again when the problems change.
    async fn show_capability_warnings(&self, connection_id: ConnectionId, response: &PluginReadResponse) {
        let warnings = response.capability_warnings.clone().unwrap_or_default();
        let plugin = &response.plugin.summary;
        let changed = {
            let mut shown = self
                .shown_capability_warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shown.insert(plugin.id.clone(), warnings.clone()).unwrap_or_default() != warnings
        };
        if warnings.is_empty() || !changed {
            return;
        }
        self.outgoing
            .send_server_notification_to_connections(
                &[connection_id],
                ServerNotification::Warning(WarningNotification {
                    thread_id: None,
                    message: format!(
                        "Parts of the plugin {} did not load: {}",
                        plugin.name,
                        warnings.join("; ")
                    ),
                }),
            )
            .await;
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

    pub(super) fn clear_plugin_runtime_caches_and_spawn_refresh(
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) {
        thread_manager.plugins_manager().clear_cache();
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
            match load_latest_config(&self.config_manager, Some(cwd.to_path_buf())).await {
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
        let local_marketplace = match (marketplace_path, remote_marketplace_name) {
            (Some(marketplace_path), None) => Some(marketplace_path),
            // The plugin id alone names a remote plugin; its detail says which marketplace owns it.
            (None, Some(_)) => None,
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid_request(
                    "plugin/read requires exactly one of marketplacePath or remoteMarketplaceName",
                ));
            }
        };
        let config_cwd = local_marketplace.as_ref().and_then(|marketplace_path| {
            marketplace_path.as_path().parent().map(Path::to_path_buf)
        });

        let config = load_latest_config(&self.config_manager, config_cwd).await?;
        let plugins_input = config.plugins_config_input();
        let auth = self.auth_manager.auth().await;
        plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::auth_mode));

        let (mut plugin, capability_warnings) = match local_marketplace {
            Some(marketplace_path) => {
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
                        let remote_plugin_service_config = plugin_service_config(&config);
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
                let plugin = PluginDetail {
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
                        must_show_installation_interstitial: None,
                        auth_policy: outcome.plugin.policy.authentication.into(),
                        availability: PluginAvailability::Available,
                        interface: outcome.plugin.interface.map(local_plugin_interface_to_info),
                        keywords: outcome.plugin.keywords,
                    },
                    share_url: None,
                    description: outcome.plugin.description,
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
                };
                let warnings = outcome.plugin.capability_warnings;
                (plugin, (!warnings.is_empty()).then_some(warnings))
            }
            None => {
                let remote_plugin_service_config = plugin_service_config(&config);
                validate_remote_plugin_id(&plugin_name)?;
                let remote_detail = codex_core_plugins::remote::fetch_remote_plugin_detail(
                    &remote_plugin_service_config,
                    auth.as_ref(),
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
                (remote_plugin_detail_to_info(remote_detail, app_summaries), None)
            }
        };

        hydrate_remote_plugin_local_versions(
            config.codex_home.as_path(),
            vec![&mut plugin.summary],
        )
        .await?;
        Ok(PluginReadResponse { plugin, capability_warnings })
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
            connectors::list_cached_connector_directory(config)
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
