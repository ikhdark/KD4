use super::config_errors::ConfigLoadResultExt;
use super::AccessibleConnectorsStatus;
use super::AppInfo;
use super::AppListUpdatedNotification;
use super::AppsListParams;
use super::AppsListResponse;
use super::AppsReadParams;
use super::AppsReadResponse;
use super::Arc;
use super::AuthManager;
use super::CancellationToken;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::CodexThread;
use super::Config;
use super::ConfigManager;
use super::ConnectionRequestId;
use super::DropGuard;
use super::Duration;
use super::EnvironmentManager;
use super::Feature;
use super::HashMap;
use super::HashSet;
use super::Instant;
use super::JSONRPCErrorError;
use super::McpManager;
use super::Mutex;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::PluginsManager;
use super::Result;
use super::ServerNotification;
use super::ThreadId;
use super::ThreadManager;
use super::connectors;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::warn;
use super::workspace_codex_plugins_enabled;
use super::workspace_settings;
use crate::app_info::app_info_to_api;
use crate::app_info::connector_metadata_to_api;
use codex_app_server_protocol_types::AppToolSummary;
use codex_connectors::ConnectorSnapshot;
use codex_core::connectors::AccessibleConnectorsGeneration;
use codex_core::connectors::AppListPolicy;
use codex_core::connectors::current_accessible_connectors_generation;
use codex_core::connectors::list_accessible_connectors_with_generation;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::ToolInfo;
use codex_mcp::tool_is_model_visible;
use codex_protocol::auth::AuthMode;
use sha2::Digest;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;

mod installed;

pub(crate) struct AppsRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    last_notified_apps: Arc<Mutex<Option<Arc<Vec<AppInfo>>>>>,
    app_list_snapshots: StdMutex<VecDeque<Arc<AppListSnapshot>>>,
    shutdown_token: CancellationToken,
    _shutdown_drop_guard: DropGuard,
}

impl AppsRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
        shutdown_token: CancellationToken,
    ) -> Self {
        let shutdown_drop_guard = shutdown_token.clone().drop_guard();
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config_manager,
            workspace_settings_cache,
            last_notified_apps: Arc::new(Mutex::new(None)),
            app_list_snapshots: StdMutex::new(VecDeque::new()),
            shutdown_token,
            _shutdown_drop_guard: shutdown_drop_guard,
        }
    }

    pub(crate) async fn apps_list(
        &self,
        request_id: &ConnectionRequestId,
        mut params: AppsListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        // Some clients carry the initial refresh flag across the entire scan.
        // Only the initial request may bypass the caches.
        if params.cursor.is_some() {
            params.force_refetch = false;
        }
        self.apps_list_inner(request_id, params)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn apps_read(
        &self,
        params: AppsReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        const APP_READ_MAX_IDS: usize = 100;

        let AppsReadParams {
            app_ids,
            include_tools,
        } = params;
        if app_ids.len() > APP_READ_MAX_IDS {
            return Err(invalid_params(format!(
                "app/read accepts at most {APP_READ_MAX_IDS} appIds"
            )));
        }

        if app_ids.is_empty() {
            return Ok(Some(
                AppsReadResponse {
                    apps: Vec::new(),
                    missing_app_ids: Vec::new(),
                }
                .into(),
            ));
        }

        let mut seen_app_ids = HashSet::new();
        let app_ids = app_ids
            .into_iter()
            .filter(|app_id| seen_app_ids.insert(app_id.clone()))
            .collect::<Vec<_>>();
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let auth = self.auth_manager.auth().await;
        if !config
            .features
            .apps_enabled_for_auth(auth.as_ref().is_some_and(CodexAuth::uses_codex_backend))
            || !workspace_codex_plugins_enabled(
                &config,
                auth.as_ref(),
                Some(&self.workspace_settings_cache),
            )
            .await
        {
            return Ok(Some(
                AppsReadResponse {
                    apps: Vec::new(),
                    missing_app_ids: app_ids,
                }
                .into(),
            ));
        }

        let loaded_plugins = self
            .thread_manager
            .plugins_manager()
            .plugins_for_config(&config.plugins_config_input())
            .await;
        let connector_snapshot =
            codex_connectors::ConnectorSnapshot::from_plugin_capability_summaries(
                loaded_plugins.capability_summaries(),
            );
        let plugin_apps = connector_snapshot.connector_ids().to_vec();
        let load_tools = async {
            if !include_tools {
                return Ok(HashMap::new());
            }
            let tools = if matches!(auth.as_ref(), Some(CodexAuth::Headers(_))) {
                self.refresh_app_tools(&config, auth.clone()).await
                    .map_err(|err| internal_error(format!("failed to read app tools: {err}")))?
            } else {
                let mcp_manager = self.thread_manager.mcp_manager();
                let status = connectors::list_accessible_connectors_from_mcp_tools_with_mcp_manager(
                    &config,
                    /*force_refetch*/ false,
                    self.thread_manager.environment_manager(),
                    Arc::clone(&mcp_manager),
                ).await.map_err(|err| internal_error(format!("failed to read app tools: {err}")))?;
                if !status.codex_apps_ready {
                    return Err(invalid_request("app tool discovery is not ready; retry app/read"));
                }
                let mcp_config = mcp_manager.runtime_config(&config).await;
                mcp_manager.codex_apps_tools_cache().current_tools(
                    config.codex_home.to_path_buf(),
                    mcp_config.codex_apps_tools_cache_key(auth.as_ref()),
                ).await.ok_or_else(|| invalid_request("app tool snapshot is unavailable; retry app/read"))?
            };
            Ok::<_, JSONRPCErrorError>(app_tool_summaries_by_connector(&tools, &seen_app_ids))
        };
        let load_metadata = async {
            connectors::list_all_connectors_with_options(
                &config,
                /*force_refetch*/ false,
                &plugin_apps,
            )
            .await
            .map_err(|err| internal_error(format!("failed to read app metadata: {err}")))
        };
        let (mut tool_summaries_by_app_id, available_apps) =
            tokio::try_join!(load_tools, load_metadata)?;
        let mut available_apps = available_apps
            .into_iter()
            .map(|app| (app.id.clone(), app))
            .collect::<HashMap<_, _>>();
        let mut apps = Vec::new();
        let mut missing_app_ids = Vec::new();
        for app_id in app_ids {
            match available_apps.remove(&app_id) {
                Some(app) => {
                    let tool_summaries = include_tools
                        .then(|| tool_summaries_by_app_id.remove(&app_id).unwrap_or_default());
                    apps.push(connector_metadata_to_api(app, tool_summaries));
                }
                None => missing_app_ids.push(app_id),
            }
        }

        Ok(Some(
            AppsReadResponse {
                apps,
                missing_app_ids,
            }
            .into(),
        ))
    }

    async fn apps_list_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: AppsListParams,
    ) -> Result<Option<AppsListResponse>, JSONRPCErrorError> {
        let installed_start = Instant::now();
        let reload = params.force_refetch;
        let thread = if let Some(thread_id) = params.thread_id.as_deref() {
            let (_, loaded_thread) = self.load_thread(thread_id).await?;
            Some(loaded_thread)
        } else {
            None
        };
        let fallback_cwd = match thread.as_ref() {
            Some(thread) => Some(thread.config_snapshot().await.cwd().to_path_buf()),
            None => None,
        };
        let mut config = self.load_latest_config(fallback_cwd).await?;

        if let Some(thread) = thread {
            let _ = config
                .features
                .set_enabled(Feature::Apps, thread.enabled(Feature::Apps));
        }

        let auth = self.auth_manager.auth().await;
        if !config
            .features
            .apps_enabled_for_auth(auth.as_ref().is_some_and(CodexAuth::uses_codex_backend))
        {
            let response = AppsListResponse {
                data: Vec::new(),
                next_cursor: None,
            };
            record_legacy_apps_installed_duration(installed_start, reload);
            return Ok(Some(response));
        }

        if !workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await
        {
            let response = AppsListResponse {
                data: Vec::new(),
                next_cursor: None,
            };
            record_legacy_apps_installed_duration(installed_start, reload);
            return Ok(Some(response));
        }

        let request = request_id.clone();
        let viewer = auth.as_ref().and_then(AppListViewer::from_auth);
        let environment_manager = self.thread_manager.environment_manager();
        let mcp_manager = self.thread_manager.mcp_manager();
        let plugins_manager = self.thread_manager.plugins_manager();
        let shutdown_token = self.shutdown_token.child_token();
        tokio::select! {
            _ = shutdown_token.cancelled() => {}
            _ = self.apps_list_task(
                request,
                params,
                viewer,
                config,
                environment_manager,
                mcp_manager,
                plugins_manager,
                installed_start,
            ) => {}
        }
        Ok(None)
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown_token.cancel();
    }

    #[allow(clippy::too_many_arguments)]
    async fn apps_list_task(
        &self,
        request_id: ConnectionRequestId,
        params: AppsListParams,
        viewer: Option<AppListViewer>,
        config: Config,
        environment_manager: Arc<EnvironmentManager>,
        mcp_manager: Arc<McpManager>,
        plugins_manager: Arc<PluginsManager>,
        installed_start: Instant,
    ) {
        let reload = params.force_refetch;
        let retry_params = params.clone();
        let retry_config = config.clone();
        let retry_environment_manager = Arc::clone(&environment_manager);
        let retry_mcp_manager = Arc::clone(&mcp_manager);
        let retry_plugins_manager = Arc::clone(&plugins_manager);
        let result = self.apps_list_response(
            params,
            viewer.as_ref(),
            config,
            environment_manager,
            mcp_manager,
            plugins_manager,
        )
        .await;
        if result.is_ok() {
            record_legacy_apps_installed_duration(installed_start, reload);
        }
        let should_retry = result
            .as_ref()
            .is_ok_and(|(_, codex_apps_ready)| !codex_apps_ready);
        self.outgoing
            .send_result(request_id, result.map(|(response, _)| response))
            .await;

        if should_retry && retry_params.cursor.is_none() && !retry_params.force_refetch {
            let mut retry_params = retry_params;
            retry_params.force_refetch = true;
            if let Err(err) = self.apps_list_response(
                retry_params,
                viewer.as_ref(),
                retry_config,
                retry_environment_manager,
                retry_mcp_manager,
                retry_plugins_manager,
            )
            .await
            {
                warn!("failed to refresh app list after codex-apps readiness retry: {err:?}");
            }
        }
    }

    async fn apps_list_response(
        &self,
        params: AppsListParams,
        viewer: Option<&AppListViewer>,
        config: Config,
        environment_manager: Arc<EnvironmentManager>,
        mcp_manager: Arc<McpManager>,
        plugins_manager: Arc<PluginsManager>,
    ) -> Result<(AppsListResponse, bool), JSONRPCErrorError> {
        let AppsListParams {
            cursor,
            limit,
            thread_id,
            force_refetch,
        } = params;
        // The wire notification has no workspace/thread identity. Only global
        // requests may publish global enablement snapshots or use global dedupe.
        let allow_global_notifications = thread_id.is_none();
        let mut request_last_notified_apps = None;

        let loaded_plugins = plugins_manager
            .plugins_for_config(&config.plugins_config_input())
            .await;
        let connector_snapshot = ConnectorSnapshot::from_plugin_capability_summaries(
            loaded_plugins.capability_summaries(),
        );
        let scope = viewer.and_then(|viewer| {
            Some(AppListScope {
                viewer: viewer.clone(),
                thread_id,
                cwd: config.cwd.to_path_buf(),
                codex_home: config.codex_home.to_path_buf(),
                policy: AppListPolicy::from_config(&config).ok()?,
                plugins: connector_snapshot.clone(),
            })
        });
        let apply_policy = |connectors| match scope.as_ref() {
            Some(scope) => scope.policy.apply(connectors),
            None => connectors::with_app_enabled_state(connectors, &config),
        };
        if !force_refetch
            && let Some(cursor) = cursor.as_deref()
            && let Some(scope) = scope.as_ref()
            && let Some(snapshot) = self.current_app_list_snapshot(&config, &mcp_manager, scope).await
        {
            if allow_global_notifications {
                send_app_list_updated_notification(
                    &self.outgoing,
                    &self.last_notified_apps,
                    &mut request_last_notified_apps,
                    Arc::clone(&snapshot.apps),
                    /*dedupe_across_requests*/ true,
                )
                .await;
            }
            return paginate_apps(&snapshot.apps, &snapshot.identity, Some(cursor), limit)
                .map(|response| (response, true));
        }

        let plugin_apps = connector_snapshot.connector_ids();
        let (mut accessible_connectors, mut all_connectors) = tokio::join!(
            connectors::list_cached_accessible_connectors_from_mcp_tools_with_mcp_manager(
                &config,
                mcp_manager.as_ref(),
            ),
            connectors::list_cached_all_connectors(&config, plugin_apps)
        );
        let cached_all_connectors = if force_refetch {
            all_connectors.clone()
        } else {
            None
        };

        let accessible_config = config.clone();
        let accessible_loader = async move {
            let result = list_accessible_connectors_with_generation(
                &accessible_config,
                force_refetch,
                Arc::clone(&environment_manager),
                mcp_manager,
            )
            .await
            .map_err(|err| format!("failed to load accessible apps: {err}"));
            AppListLoadResult::Accessible(result)
        };

        let all_config = config.clone();
        let directory_loader = async move {
            let result = connectors::list_all_connectors_with_generation(
                &all_config,
                force_refetch,
                plugin_apps,
            )
            .await
            .map_err(|err| format!("failed to list apps: {err}"));
            AppListLoadResult::Directory(result)
        };
        tokio::pin!(accessible_loader);
        tokio::pin!(directory_loader);

        let app_list_deadline = tokio::time::Instant::now() + APP_LIST_LOAD_TIMEOUT;
        let mut accessible_loaded = false;
        let mut all_loaded = false;
        let mut codex_apps_ready = true;
        let mut accessible_generation = None;
        let mut directory_generation = None;
        if allow_global_notifications
            && (accessible_connectors.is_some() || all_connectors.is_some())
        {
            let merged = apply_policy(merge_loaded_apps(
                all_connectors.as_deref(),
                accessible_connectors.as_deref(),
            ));
            if should_send_app_list_updated_notification(
                merged.as_slice(),
                accessible_loaded,
                all_loaded,
            ) {
                send_app_list_updated_notification(
                    &self.outgoing,
                    &self.last_notified_apps,
                    &mut request_last_notified_apps,
                    Arc::new(merged),
                    !force_refetch,
                )
                .await;
            }
        }

        loop {
            let result = next_app_list_load(
                accessible_loader.as_mut(),
                directory_loader.as_mut(),
                accessible_loaded,
                all_loaded,
                app_list_deadline,
            )
            .await?;

            match result {
                AppListLoadResult::Accessible(Ok((status, generation))) => {
                    accessible_generation = generation;
                    accessible_connectors = Some(status.connectors);
                    accessible_loaded = true;
                    codex_apps_ready = status.codex_apps_ready;
                }
                AppListLoadResult::Accessible(Err(err)) => {
                    return Err(internal_error(err));
                }
                AppListLoadResult::Directory(Ok((connectors, generation))) => {
                    directory_generation = generation;
                    all_connectors = Some(connectors);
                    all_loaded = true;
                }
                AppListLoadResult::Directory(Err(err)) => {
                    return Err(internal_error(err));
                }
            }

            let complete = accessible_loaded && all_loaded;
            let merged = if complete {
                connectors::merge_connectors_with_accessible(
                    all_connectors.take().unwrap_or_default(),
                    accessible_connectors.take().unwrap_or_default(),
                    /*all_connectors_loaded*/ true,
                )
            } else if allow_global_notifications {
                let all_connectors_for_update = if cached_all_connectors.is_some() {
                    cached_all_connectors.as_deref()
                } else {
                    all_connectors.as_deref()
                };
                let accessible_connectors_for_update = if force_refetch && !accessible_loaded {
                    None
                } else {
                    accessible_connectors.as_deref()
                };
                merge_loaded_apps(all_connectors_for_update, accessible_connectors_for_update)
            } else {
                continue;
            };
            let merged = Arc::new(apply_policy(merged));
            if allow_global_notifications
                && should_send_app_list_updated_notification(
                    merged.as_slice(),
                    accessible_loaded,
                    all_loaded,
                )
            {
                send_app_list_updated_notification(
                    &self.outgoing,
                    &self.last_notified_apps,
                    &mut request_last_notified_apps,
                    Arc::clone(&merged),
                    !force_refetch,
                )
                .await;
            }

            if complete {
                let identity = app_list_identity(&merged)?;
                let response = paginate_apps(&merged, &identity, cursor.as_deref(), limit)?;
                if codex_apps_ready
                    && response.next_cursor.is_some()
                    && let (Some(scope), Some(directory), Some(accessible)) =
                        (scope, directory_generation, accessible_generation)
                {
                    self.retain_app_list_snapshot(AppListSnapshot {
                        scope,
                        directory,
                        accessible,
                        apps: merged,
                        identity,
                    });
                }
                return Ok((response, codex_apps_ready));
            }
        }
    }

    async fn current_app_list_snapshot(
        &self,
        config: &Config,
        mcp_manager: &McpManager,
        scope: &AppListScope,
    ) -> Option<Arc<AppListSnapshot>> {
        let candidate = self
            .app_list_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|snapshot| &snapshot.scope == scope)
            .cloned()?;
        let auth_manager =
            AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
        let auth = auth_manager.auth().await?;
        if AppListViewer::from_auth(&auth).as_ref() != Some(&scope.viewer) {
            return None;
        }
        let directory = connectors::current_directory_connector_generation(config, &auth)?;
        if !candidate.directory.matches(&directory) {
            return None;
        }
        let accessible = current_accessible_connectors_generation(config, &auth, mcp_manager).await?;
        // Bracket the MCP read: both the viewer and directory publication
        // must still be current after the async work.
        let auth = auth_manager.auth_cached()?;
        if AppListViewer::from_auth(&auth).as_ref() != Some(&scope.viewer) {
            return None;
        }
        let directory = connectors::current_directory_connector_generation(config, &auth)?;
        (candidate.directory.matches(&directory) && candidate.accessible.matches(&accessible))
            .then_some(candidate)
    }

    fn retain_app_list_snapshot(&self, snapshot: AppListSnapshot) {
        if snapshot.apps.len() > MAX_RETAINED_APP_LIST_APPS {
            return;
        }
        let mut retained = self
            .app_list_snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut retired = Vec::new();
        if let Some(index) = retained
            .iter()
            .position(|previous| previous.scope == snapshot.scope)
        {
            retired.extend(retained.remove(index));
        }
        while retained.len() >= MAX_RETAINED_APP_LIST_SNAPSHOTS
            || snapshot.apps.len() + retained.iter().map(|entry| entry.apps.len()).sum::<usize>()
                > MAX_RETAINED_APP_LIST_APPS
        {
            retired.extend(retained.pop_front());
        }
        retained.push_back(Arc::new(snapshot));
        drop(retained);
        drop(retired);
    }

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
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
}

async fn next_app_list_load<A, D>(
    mut accessible_loader: Pin<&mut A>,
    mut directory_loader: Pin<&mut D>,
    accessible_loaded: bool,
    all_loaded: bool,
    deadline: tokio::time::Instant,
) -> Result<AppListLoadResult, JSONRPCErrorError>
where
    A: Future<Output = AppListLoadResult>,
    D: Future<Output = AppListLoadResult>,
{
    let deadline_error = || {
        let timeout_seconds = APP_LIST_LOAD_TIMEOUT.as_secs();
        internal_error(format!(
            "timed out waiting for app lists after {timeout_seconds} seconds"
        ))
    };
    if tokio::time::Instant::now() >= deadline {
        return Err(deadline_error());
    }

    let load = async {
        // Keep the accessible/directory competition unbiased. Only the
        // deadline takes precedence over a loader that became ready with it.
        tokio::select! {
            result = &mut accessible_loader, if !accessible_loaded => result,
            result = &mut directory_loader, if !all_loaded => result,
            else => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(deadline_error()),
        result = load => {
            // A loader's synchronous poll can cross the cutoff.
            if tokio::time::Instant::now() >= deadline {
                Err(deadline_error())
            } else {
                Ok(result)
            }
        }
    }
}

fn app_tool_summaries_by_connector(
    tools: &[ToolInfo],
    requested_ids: &HashSet<String>,
) -> HashMap<String, Vec<AppToolSummary>> {
    let mut summaries = HashMap::<String, Vec<AppToolSummary>>::new();
    for tool in tools {
        if tool.server_name != CODEX_APPS_MCP_SERVER_NAME || !tool_is_model_visible(tool) {
            continue;
        }
        if codex_connectors::connector_tool_is_synthetic(
            tool.tool
                .meta
                .as_deref()
                .and_then(|meta| meta.get(MCP_TOOL_CODEX_APPS_META_KEY)),
        ) {
            continue;
        }
        let Some(connector_id) = tool
            .connector_id
            .as_deref()
            .map(str::trim)
            .filter(|connector_id| !connector_id.is_empty())
        else {
            continue;
        };
        if !requested_ids.contains(connector_id) {
            continue;
        }
        summaries
            .entry(connector_id.to_string())
            .or_default()
            .push(AppToolSummary {
                name: tool.tool.name.to_string(),
                title: tool.tool.title.as_deref().map(str::to_string),
                description: tool
                    .tool
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .to_string(),
            });
    }
    summaries
}

const APP_LIST_LOAD_TIMEOUT: Duration = Duration::from_secs(90);
// `app/list` is the legacy request-path baseline for the `app/installed` endpoint;
// `path=legacy` keeps it separate from the new snapshot-backed implementation in dashboards.
const APPS_INSTALLED_DURATION_METRIC: &str = "codex.apps.installed.duration_ms";

fn record_legacy_apps_installed_duration(started_at: Instant, reload: bool) {
    let reload = if reload { "true" } else { "false" };
    if let Some(metrics) = codex_otel::global() {
        let _ = metrics.record_duration(
            APPS_INSTALLED_DURATION_METRIC,
            started_at.elapsed(),
            &[("path", "legacy"), ("reload", reload)],
        );
    }
}

// Retain only a bounded number of derived catalogs. Their usability is
// governed solely by the directory and MCP owners, not by another TTL.
const MAX_RETAINED_APP_LIST_SNAPSHOTS: usize = 8;
const MAX_RETAINED_APP_LIST_APPS: usize = 16_384;

#[derive(Clone, PartialEq, Eq)]
struct AppListViewer {
    mode: AuthMode,
    account_id: String,
    user_id: String,
    workspace: bool,
}

impl AppListViewer {
    fn from_auth(auth: &CodexAuth) -> Option<Self> {
        let account_id = auth.get_account_id()?;
        let user_id = auth.get_chatgpt_user_id()?;
        (auth.uses_codex_backend() && !account_id.is_empty() && !user_id.is_empty()).then(|| Self {
            mode: auth.api_auth_mode(),
            account_id,
            user_id,
            workspace: auth.is_workspace_account(),
        })
    }
}

#[derive(PartialEq)]
struct AppListScope {
    viewer: AppListViewer,
    thread_id: Option<String>,
    cwd: PathBuf,
    codex_home: PathBuf,
    policy: AppListPolicy,
    plugins: ConnectorSnapshot,
}

struct AppListSnapshot {
    scope: AppListScope,
    directory: connectors::DirectoryConnectorsGeneration,
    accessible: AccessibleConnectorsGeneration,
    apps: Arc<Vec<AppInfo>>,
    identity: String,
}

enum AppListLoadResult {
    Accessible(Result<(AccessibleConnectorsStatus, Option<AccessibleConnectorsGeneration>), String>),
    Directory(Result<(Vec<AppInfo>, Option<connectors::DirectoryConnectorsGeneration>), String>),
}

fn merge_loaded_apps(
    all_connectors: Option<&[AppInfo]>,
    accessible_connectors: Option<&[AppInfo]>,
) -> Vec<AppInfo> {
    let all_connectors_loaded = all_connectors.is_some();
    let all = all_connectors.map_or_else(Vec::new, <[AppInfo]>::to_vec);
    let accessible = accessible_connectors.map_or_else(Vec::new, <[AppInfo]>::to_vec);
    connectors::merge_connectors_with_accessible(all, accessible, all_connectors_loaded)
}

fn should_send_app_list_updated_notification(
    connectors: &[AppInfo],
    accessible_loaded: bool,
    all_loaded: bool,
) -> bool {
    connectors.iter().any(|connector| connector.is_accessible) || (accessible_loaded && all_loaded)
}

fn app_list_identity(connectors: &[AppInfo]) -> Result<String, JSONRPCErrorError> {
    // Preserve the cursor's binding to ordered identity and effective policy.
    let snapshot = connectors
        .iter()
        .map(|app| (&app.id, app.is_enabled, app.is_accessible, &app.plugin_display_names))
        .collect::<Vec<_>>();
    let serialized =
        serde_json::to_vec(&snapshot).map_err(|error| internal_error(error.to_string()))?;
    Ok(hex::encode(sha2::Sha256::digest(serialized)))
}

fn paginate_apps(
    connectors: &[AppInfo],
    identity: &str,
    cursor: Option<&str>,
    limit: Option<u32>,
) -> Result<AppsListResponse, JSONRPCErrorError> {
    let total = connectors.len();
    let start = match cursor {
        None => 0,
        Some(cursor) => {
            let (snapshot, offset) = cursor
                .split_once(':')
                .ok_or_else(|| invalid_request("invalid app cursor; restart pagination"))?;
            if snapshot != identity {
                return Err(invalid_request("app catalog changed; restart pagination"));
            }
            offset
                .parse::<usize>()
                .map_err(|_| invalid_request("invalid app cursor"))?
        }
    };
    if start > total {
        return Err(invalid_request(format!(
            "cursor {start} exceeds total apps {total}"
        )));
    }

    let effective_limit = limit.unwrap_or(total as u32).max(1) as usize;
    let end = start.saturating_add(effective_limit).min(total);
    let data = connectors[start..end]
        .iter()
        .cloned()
        .map(app_info_to_api)
        .collect();
    let next_cursor = if end < total {
        Some(format!("{identity}:{end}"))
    } else {
        None
    };

    Ok(AppsListResponse { data, next_cursor })
}

async fn send_app_list_updated_notification(
    outgoing: &Arc<OutgoingMessageSender>,
    last_notified_apps: &Mutex<Option<Arc<Vec<AppInfo>>>>,
    request_last_notified_apps: &mut Option<Arc<Vec<AppInfo>>>,
    data: Arc<Vec<AppInfo>>,
    dedupe_across_requests: bool,
) {
    let mut last_notified_apps = last_notified_apps.lock().await;
    let same_data = |previous: &Arc<Vec<AppInfo>>| {
        Arc::ptr_eq(previous, &data) || previous == &data
    };
    if request_last_notified_apps.as_ref().is_some_and(same_data)
        || (dedupe_across_requests && last_notified_apps.as_ref().is_some_and(same_data))
    {
        *request_last_notified_apps = Some(data);
        return;
    }
    // Advisory snapshots must not stall discovery. Enqueue and record success
    // atomically, without awaiting queue capacity while holding the dedupe lock.
    if outgoing.try_send_server_notification(ServerNotification::AppListUpdated(
        AppListUpdatedNotification {
            data: data.iter().cloned().map(app_info_to_api).collect(),
        },
    )) {
        *request_last_notified_apps = Some(Arc::clone(&data));
        *last_notified_apps = Some(data);
    }
}

