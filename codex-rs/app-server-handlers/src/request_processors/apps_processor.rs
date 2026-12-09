use super::config_errors::ConfigLoadResultExt;
use super::AppsReadParams;
use super::AppsReadResponse;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::Config;
use super::ConfigManager;
use super::HashMap;
use super::HashSet;
use super::JSONRPCErrorError;
use super::PathBuf;
use super::Result;
use super::ThreadId;
use super::ThreadManager;
use super::connectors;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::workspace_codex_plugins_enabled;
use super::workspace_settings;
use crate::app_info::connector_metadata_to_api;
use codex_app_server_protocol_types::AppsInstalledParams;
use codex_app_server_protocol_types::AppsInstalledResponse;
use codex_connectors::ConnectorSnapshot;

pub(crate) struct AppsRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    config_manager: ConfigManager,
    workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
}

impl AppsRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            config_manager,
            workspace_settings_cache,
        }
    }

    pub(crate) async fn apps_installed(
        &self,
        params: AppsInstalledParams,
    ) -> Result<AppsInstalledResponse, JSONRPCErrorError> {
        let config = match params.thread_id {
            Some(thread_id) => {
                let thread_id = ThreadId::from_string(&thread_id)
                    .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
                let thread = self
                    .thread_manager
                    .get_thread(thread_id)
                    .await
                    .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;
                let thread_config = thread.config().await;
                self.config_manager
                    .load_latest_config_for_thread(thread_config.as_ref())
                    .await
                    .map_config_load_error()?
            }
            None => self.load_latest_config(/*fallback_cwd*/ None).await?,
        };
        let auth = self.auth_manager.auth().await;
        if auth.is_none()
            || !workspace_codex_plugins_enabled(
                &config,
                auth.as_ref(),
                Some(&self.workspace_settings_cache),
            )
            .await
        {
            return Ok(AppsInstalledResponse { apps: Vec::new() });
        }

        // Hosted HTTP MCP was the only trusted producer. The generic subprocess
        // MCP catalog and the app directory cannot attest connector installation.
        let operation = if params.force_refresh { "refresh" } else { "read" };
        Err(internal_error(format!(
            "cannot {operation} installed app snapshot: no supported connector runtime publishes it"
        )))
    }

    pub(crate) async fn apps_read(
        &self,
        params: AppsReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        const APP_READ_MAX_IDS: usize = 100;

        let AppsReadParams { app_ids } = params;
        if app_ids.len() > APP_READ_MAX_IDS {
            return Err(invalid_params(format!(
                "app/read accepts at most {APP_READ_MAX_IDS} appIds"
            )));
        }

        let mut seen_app_ids = HashSet::new();
        let app_ids = app_ids
            .into_iter()
            .filter(|app_id| seen_app_ids.insert(app_id.clone()))
            .collect::<Vec<_>>();
        if app_ids.is_empty() {
            return Ok(Some(
                AppsReadResponse {
                    apps: Vec::new(),
                    missing_app_ids: Vec::new(),
                }
                .into(),
            ));
        }

        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let auth = self.auth_manager.auth().await;
        if auth.is_none()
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
        let declarations = ConnectorSnapshot::from_plugin_capability_summaries(
            loaded_plugins.capability_summaries(),
        );
        // The directory and plugin declarations provide display metadata only.
        // Neither is evidence of installation or runtime availability.
        let directory = connectors::list_connector_directory(&config, declarations.connector_ids())
            .await
            .map_err(|err| internal_error(format!("failed to read app metadata: {err}")))?;
        let mut directory_by_id = directory
            .into_iter()
            .map(|app| (app.id.clone(), app))
            .collect::<HashMap<_, _>>();
        let mut apps = Vec::new();
        let mut missing_app_ids = Vec::new();
        for app_id in app_ids {
            match directory_by_id.remove(&app_id) {
                Some(app) => apps.push(connector_metadata_to_api(app)),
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
