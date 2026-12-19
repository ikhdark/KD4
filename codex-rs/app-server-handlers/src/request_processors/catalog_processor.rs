mod skills_and_hooks;

use super::config_errors::ConfigLoadResultExt;
use super::AbsolutePathBuf;
use super::ApiExperimentalFeature;
use super::ApiExperimentalFeatureStage;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CollaborationModeListParams;
use super::CollaborationModeListResponse;
use super::Config;
use super::ConfigLayerStack;
use super::ConfigManager;
use super::ExperimentalFeatureListParams;
use super::ExperimentalFeatureListResponse;
use super::JSONRPCErrorError;
use super::ModelListParams;
use super::ModelListResponse;
use super::OutgoingMessageSender;
use super::Path;
use super::PathBuf;
use super::PermissionProfileListParams;
use super::PermissionProfileListResponse;
use super::PermissionProfileSummary;
use super::Result;
use super::SkillsWatcher;
use super::Stage;
use super::ThreadId;
use super::ThreadManager;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::workspace_settings;
use codex_core::build_models_manager;
use codex_core::config::permission_profile_catalog;
use codex_models_manager::manager::SharedModelsManager;
use sha2::Digest;

fn catalog_page_size(limit: Option<u32>) -> usize {
    limit.unwrap_or(100).clamp(1, 1_000) as usize
}

#[derive(Clone)]
pub(crate) struct CatalogRequestProcessor {
    pub(super) outgoing: Arc<OutgoingMessageSender>,
    pub(super) skills_watcher: Arc<SkillsWatcher>,
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) models_manager: SharedModelsManager,
    pub(super) config: Arc<Config>,
    pub(super) config_manager: ConfigManager,
    pub(super) workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    current_catalogs: Arc<std::sync::Mutex<Vec<CurrentCatalog>>>,
    pagination: Arc<std::sync::Mutex<ModelPaginationState>>,
}

struct CurrentCatalog {
    codex_home: AbsolutePathBuf,
    http_clients: codex_http_client::HttpClientFactory,
    manager: SharedModelsManager,
    _worker: crate::models_refresh_worker::ModelsRefreshWorker,
}

struct ModelPaginationState {
    nonce: String,
    generation: u64,
    identity: Option<String>,
    snapshot: Option<(
        SharedModelsManager,
        Arc<Vec<codex_protocol::openai_models::ModelPreset>>,
    )>,
}

impl Default for ModelPaginationState {
    fn default() -> Self {
        Self {
            nonce: uuid::Uuid::now_v7().to_string(),
            generation: 0,
            identity: None,
            snapshot: None,
        }
    }
}

impl ModelPaginationState {
    fn bind(
        &mut self,
        manager: SharedModelsManager,
        models: Arc<Vec<codex_protocol::openai_models::ModelPreset>>,
        identity: Option<String>,
    ) {
        if self.identity == identity
            && self
                .snapshot
                .as_ref()
                .is_some_and(|(old_manager, old_models)| {
                    Arc::ptr_eq(old_manager, &manager)
                        && (Arc::ptr_eq(old_models, &models) || old_models == &models)
                })
        {
            return;
        }
        match self.generation.checked_add(1) {
            Some(generation) => self.generation = generation,
            None => {
                // Start a fresh cursor epoch rather than reuse a generation, so no
                // earlier cursor can resume against the newly bound catalog.
                self.nonce = uuid::Uuid::now_v7().to_string();
                self.generation = 0;
            }
        }
        self.identity = identity;
        self.snapshot = Some((manager, models));
    }

    fn cursor(&self, hidden: bool, index: usize) -> String {
        format!(
            "v1:{}:{}:{}:{index}",
            self.nonce,
            self.generation,
            u8::from(hidden)
        )
    }

    fn start(
        &self,
        cursor: Option<&str>,
        hidden: bool,
        total: usize,
    ) -> Result<usize, JSONRPCErrorError> {
        let Some(cursor) = cursor else {
            return Ok(0);
        };
        if cursor == "0" {
            return Ok(0);
        } // Legacy restart, never a continuation.
        let prefix = format!(
            "v1:{}:{}:{}:",
            self.nonce,
            self.generation,
            u8::from(hidden)
        );
        let Some(index) = cursor.strip_prefix(&prefix) else {
            if cursor.starts_with("v1:") || cursor.parse::<usize>().is_ok() {
                return Err(invalid_request(
                    "stale model cursor; restart model/list without a cursor",
                ));
            }
            return Err(invalid_request(format!("invalid cursor: {cursor}")));
        };
        let start = index
            .parse::<usize>()
            .map_err(|_| invalid_request(format!("invalid cursor: {cursor}")))?;
        if start > total {
            return Err(invalid_request(format!(
                "cursor {start} exceeds total models {total}"
            )));
        }
        Ok(start)
    }
}

impl CatalogRequestProcessor {
    pub(crate) fn new(
        outgoing: Arc<OutgoingMessageSender>,
        skills_watcher: Arc<SkillsWatcher>,
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config: Arc<Config>,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    ) -> Self {
        let models_manager = thread_manager.get_models_manager();
        Self {
            outgoing,
            skills_watcher,
            auth_manager,
            thread_manager,
            models_manager,
            config,
            config_manager,
            workspace_settings_cache,
            current_catalogs: Arc::default(),
            pagination: Arc::default(),
        }
    }

    pub(crate) async fn model_list(
        &self,
        params: ModelListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let config = self.load_latest_config(None).await?;
        let http_clients = config.http_client_factory();
        let manager = if config.codex_home == self.config.codex_home {
            self.models_manager.clone()
        } else {
            let mut catalogs = self
                .current_catalogs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = catalogs.iter().find(|entry| {
                entry.codex_home == config.codex_home
                    && entry.http_clients == http_clients
            }) {
                entry.manager.clone()
            } else {
                let manager = build_models_manager(&config, Arc::clone(&self.auth_manager));
                let worker = crate::models_refresh_worker::spawn(&manager, http_clients.clone());
                if catalogs.len() == 8 {
                    catalogs.remove(0);
                }
                catalogs.push(CurrentCatalog {
                    codex_home: config.codex_home,
                    http_clients: http_clients.clone(),
                    manager: manager.clone(),
                    _worker: worker,
                });
                manager
            }
        };
        Self::list_models(manager, http_clients, params, &self.pagination)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn experimental_feature_list(
        &self,
        params: ExperimentalFeatureListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.experimental_feature_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn permission_profile_list(
        &self,
        params: PermissionProfileListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.permission_profile_list_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    /// Remote and desktop clients load task settings from this list. KD4 has a
    /// single collaboration mode, so it reports only the default preset.
    pub(crate) async fn collaboration_mode_list(
        &self,
        params: CollaborationModeListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let CollaborationModeListParams {} = params;
        let default_mode = codex_app_server_protocol_types::CollaborationModeMask {
            name: "Default".to_string(),
            mode: Some(codex_app_server_protocol_types::ModeKind::Default),
            model: None,
            reasoning_effort: None,
        };
        Ok(Some(
            CollaborationModeListResponse {
                data: vec![default_mode],
            }
            .into(),
        ))
    }

    async fn resolve_cwd_config(
        &self,
        cwd: &Path,
    ) -> Result<(AbsolutePathBuf, ConfigLayerStack), JSONRPCErrorError> {
        let cwd_abs =
            AbsolutePathBuf::relative_to_current_dir(cwd).map_err(|err| invalid_params(err.to_string()))?;
        let config_layer_stack = self
            .config_manager
            .load_config_layers_for_cwd(cwd_abs.clone())
            .await
            .map_config_load_error()?;

        Ok((cwd_abs, config_layer_stack))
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

    async fn list_models(
        models_manager: SharedModelsManager,
        http_client_factory: codex_http_client::HttpClientFactory,
        params: ModelListParams,
        pagination: &std::sync::Mutex<ModelPaginationState>,
    ) -> Result<ModelListResponse, JSONRPCErrorError> {
        let ModelListParams {
            limit,
            cursor,
            include_hidden,
        } = params;
        let identity = models_manager.catalog_identity();
        let snapshot = models_manager
            .list_models_shared(http_client_factory)
            .await
            .map_err(|err| internal_error(format!("failed to list models: {err}")))?;
        if models_manager.catalog_identity() != identity {
            return Err(invalid_request(
                "model catalog identity changed; restart model/list without a cursor",
            ));
        }
        let hidden = include_hidden.unwrap_or(false);
        let models = snapshot
            .iter()
            .filter(|preset| hidden || preset.show_in_picker)
            .collect::<Vec<_>>();
        let total = models.len();
        let mut pagination = pagination
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pagination.bind(models_manager, Arc::clone(&snapshot), identity);
        let start = pagination.start(cursor.as_deref(), hidden, total)?;

        let effective_limit = catalog_page_size(limit);

        let end = start.saturating_add(effective_limit).min(total);
        let items = models[start..end].iter()
            .map(|preset| crate::models::model_from_preset((*preset).clone()))
            .collect();
        let next_cursor = if end < total {
            Some(pagination.cursor(hidden, end))
        } else {
            None
        };
        Ok(ModelListResponse {
            data: items,
            next_cursor,
        })
    }

    async fn experimental_feature_list_response(
        &self,
        params: ExperimentalFeatureListParams,
    ) -> Result<ExperimentalFeatureListResponse, JSONRPCErrorError> {
        let ExperimentalFeatureListParams {
            cursor,
            limit,
            thread_id,
        } = params;
        let start = match cursor {
            Some(cursor) => match cursor.parse::<usize>() {
                Ok(idx) => idx,
                Err(_) => return Err(invalid_request(format!("invalid cursor: {cursor}"))),
            },
            None => 0,
        };
        let total = codex_features::user_settable_features().count();
        if start > total {
            return Err(invalid_request(format!(
                "cursor {start} exceeds total feature flags {total}"
            )));
        }
        // Clamp to 1 so limit=0 cannot return a non-advancing page.
        let effective_limit = limit.map_or(total, |limit| limit.max(1) as usize);
        let end = start.saturating_add(effective_limit).min(total);

        let mut active = None;
        let config = match thread_id.as_deref() {
            Some(thread_id) => {
                let thread_id = ThreadId::from_string(thread_id)
                    .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
                let thread = self
                    .thread_manager
                    .get_thread(thread_id)
                    .await
                    .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;
                let thread_config = thread.config().await;
                active = Some(Arc::clone(&thread_config));
                self.config_manager
                    .load_latest_config_for_thread(thread_config.as_ref())
                    .await
                    .map_config_load_error()?
            }
            None => self.load_latest_config(/*fallback_cwd*/ None).await?,
        };
        let data = codex_features::user_settable_features()
            .skip(start)
            .take(end - start)
            .map(|spec| {
                let (stage, display_name, description, announcement) = match spec.stage {
                    Stage::Experimental {
                        name,
                        menu_description,
                        announcement,
                    } => (
                        ApiExperimentalFeatureStage::Beta,
                        Some(name.to_string()),
                        Some(menu_description.to_string()),
                        Some(announcement.to_string()),
                    ),
                    Stage::UnderDevelopment => (
                        ApiExperimentalFeatureStage::UnderDevelopment,
                        None,
                        None,
                        None,
                    ),
                    Stage::Stable => (ApiExperimentalFeatureStage::Stable, None, None, None),
                    Stage::Deprecated => {
                        (ApiExperimentalFeatureStage::Deprecated, None, None, None)
                    }
                    Stage::Internal => (ApiExperimentalFeatureStage::Removed, None, None, None),
                };

                ApiExperimentalFeature {
                    name: spec.key.to_string(),
                    stage,
                    display_name,
                    description,
                    announcement,
                    enabled: match (&active, spec.consumer) {
                        (Some(thread), codex_features::FeatureConsumer::Runtime) => thread.features.enabled(spec.id),
                        _ => config.features.enabled(spec.id),
                    },
                    default_enabled: spec.default_enabled,
                    consumer: Some(match spec.consumer {
                        codex_features::FeatureConsumer::Runtime => {
                            codex_app_server_protocol_types::ExperimentalFeatureConsumer::Runtime
                        }
                        codex_features::FeatureConsumer::Client => {
                            codex_app_server_protocol_types::ExperimentalFeatureConsumer::Client
                        }
                    }),
                }
            })
            .collect::<Vec<_>>();

        let next_cursor = if end < total {
            Some(end.to_string())
        } else {
            None
        };

        Ok(ExperimentalFeatureListResponse { data, next_cursor })
    }

    async fn permission_profile_list_response(
        &self,
        params: PermissionProfileListParams,
    ) -> Result<PermissionProfileListResponse, JSONRPCErrorError> {
        let PermissionProfileListParams { cursor, limit, cwd } = params;
        let cwd_identity = cwd.clone();
        let (policy_cwd, config_layer_stack) = match cwd {
            Some(cwd) => self.resolve_cwd_config(&PathBuf::from(cwd)).await?,
            None => (
                self.config.cwd.clone(),
                self.config_manager
                    .load_config_layers(/*cwd*/ None)
                    .await
                    .map_config_load_error()?,
            ),
        };
        let profiles = permission_profile_catalog(&config_layer_stack, policy_cwd.as_path())
            .map_err(|err| internal_error(format!("failed to resolve permission profiles: {err}")))?
            .into_iter()
            .map(|profile| PermissionProfileSummary {
                id: profile.id,
                description: profile.description,
                allowed: profile.allowed,
            })
            .collect::<Vec<_>>();
        let total = profiles.len();
        let identity = hex::encode(sha2::Sha256::digest(serde_json::to_vec(&(&cwd_identity, &profiles))
            .map_err(|error| internal_error(error.to_string()))?));
        let effective_limit = catalog_page_size(limit);
        let start = match cursor {
            Some(cursor) => {
                let (snapshot, offset) = cursor.split_once(':').ok_or_else(|| invalid_request("invalid permission profile cursor; restart pagination"))?;
                if snapshot != identity { return Err(invalid_request("permission profiles changed; restart pagination")); }
                offset.parse::<usize>().map_err(|_| invalid_request("invalid permission profile cursor"))?
            }
            None => 0,
        };

        if start > total {
            return Err(invalid_request(format!(
                "cursor {start} exceeds total permission profiles {total}"
            )));
        }

        let end = start.saturating_add(effective_limit).min(total);
        let data = profiles[start..end].to_vec();
        let next_cursor = (end < total).then(|| format!("{identity}:{end}"));

        Ok(PermissionProfileListResponse { data, next_cursor })
    }
}
