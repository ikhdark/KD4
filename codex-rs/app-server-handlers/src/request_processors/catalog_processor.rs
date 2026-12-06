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
use super::ConfigEdit;
use super::ConfigEditsBuilder;
use super::ConfigLayerStack;
use super::ConfigManager;
use super::ConfigOverrides;
use super::ExperimentalFeatureListParams;
use super::ExperimentalFeatureListResponse;
use super::Feature;
use super::HashSet;
use std::collections::HashMap;
use super::HookMetadata;
use super::HooksListParams;
use super::HooksListResponse;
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
use super::ServerNotification;
use super::SkillsConfigWriteParams;
use super::SkillsConfigWriteResponse;
use super::SkillsExtraRootsSetParams;
use super::SkillsExtraRootsSetResponse;
use super::SkillsListParams;
use super::SkillsListResponse;
use super::SkillsWatcher;
use super::Stage;
use super::ThreadId;
use super::ThreadManager;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::workspace_codex_plugins_enabled;
use super::workspace_settings;
use codex_core::config::permission_profile_catalog;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::timing::observations;
use futures::StreamExt;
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
    provider_id: String,
    provider: codex_model_provider_info::ModelProviderInfo,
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

const SKILLS_LIST_CWD_CONCURRENCY: usize = 5;

fn skills_to_info<'a>(
    skills: impl Iterator<Item = &'a codex_core::skills::SkillMetadata>,
    disabled_paths: &HashSet<AbsolutePathBuf>,
) -> Vec<codex_app_server_protocol_types::SkillMetadata> {
    skills
        .map(|skill| {
            let enabled =
                skill.source.is_some() || !disabled_paths.contains(&skill.path_to_skills_md);
            codex_app_server_protocol_types::SkillMetadata {
                name: skill.name.clone(),
                description: skill.description.clone(),
                short_description: skill.short_description.clone(),
                interface: skill.interface.clone().map(Into::into),
                dependencies: skill.dependencies.clone().map(Into::into),
                path: skill.path_to_skills_md.clone(),
                scope: skill.scope.into(),
                enabled,
            }
        })
        .collect()
}

fn skills_list_error(
    index: usize,
    cwd: PathBuf,
    message: String,
) -> (usize, codex_app_server_protocol_types::SkillsListEntry) {
    let error = codex_app_server_protocol_types::SkillErrorInfo {
        path: cwd.clone(),
        message,
    };
    (
        index,
        codex_app_server_protocol_types::SkillsListEntry {
            cwd,
            skills: Vec::new(),
            errors: vec![error],
        },
    )
}

fn hooks_to_info(hooks: &[codex_hooks::HookListEntry]) -> Vec<HookMetadata> {
    hooks
        .iter()
        .map(|hook| HookMetadata {
            key: hook.key.clone(),
            event_name: hook.event_name.into(),
            handler_type: hook.handler_type.into(),
            matcher: hook.matcher.clone(),
            command: hook.command.clone(),
            timeout_sec: hook.timeout_sec,
            status_message: hook.status_message.clone(),
            source_path: hook.source_path.clone(),
            source: hook.source.into(),
            plugin_id: hook.plugin_id.clone(),
            display_order: hook.display_order,
            enabled: hook.enabled,
            is_managed: hook.is_managed,
            current_hash: hook.current_hash.clone(),
            trust_status: hook.trust_status.into(),
        })
        .collect()
}

fn errors_to_info(
    errors: &[codex_core::skills::SkillError],
) -> Vec<codex_app_server_protocol_types::SkillErrorInfo> {
    errors
        .iter()
        .map(|err| codex_app_server_protocol_types::SkillErrorInfo {
            path: err.path.to_path_buf(),
            message: err.message.clone(),
        })
        .collect()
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

    pub(crate) async fn skills_list(
        &self,
        params: SkillsListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_list_response(params, |_| true)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn hooks_list(
        &self,
        params: HooksListParams,
        observation_id: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.hooks_list_response(params, observation_id)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn skills_config_write(
        &self,
        params: SkillsConfigWriteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_config_write_response_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn skills_extra_roots_set(
        &self,
        params: SkillsExtraRootsSetParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_extra_roots_set_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn model_list(
        &self,
        params: ModelListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let config = self.load_latest_config(None).await?;
        let http_clients = config.http_client_factory();
        let manager = if config.model_provider_id == self.config.model_provider_id
            && config.model_provider == self.config.model_provider
        {
            self.models_manager.clone()
        } else {
            let mut catalogs = self
                .current_catalogs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = catalogs.iter().find(|entry| {
                entry.provider_id == config.model_provider_id
                    && entry.provider == config.model_provider
                    && entry.http_clients == http_clients
            }) {
                entry.manager.clone()
            } else {
                let provider = codex_model_provider::create_model_provider(
                    config.model_provider.clone(),
                    Some(self.auth_manager.clone()),
                );
                // Manual catalogs belong to process startup, not subsequent config writes.
                let manager = provider.models_manager(
                    &config.model_provider_id,
                    config.codex_home.to_path_buf(),
                    self.config.model_catalog.clone(),
                );
                let worker = crate::models_refresh_worker::spawn(&manager, http_clients.clone());
                if catalogs.len() == 8 {
                    catalogs.remove(0);
                }
                catalogs.push(CurrentCatalog {
                    provider_id: config.model_provider_id,
                    provider: config.model_provider,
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

    pub(crate) async fn collaboration_mode_list(
        &self,
        params: CollaborationModeListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        Self::list_collaboration_modes(self.models_manager.clone(), params)
            .await
            .map(|response| Some(response.into()))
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
            .list_models_shared(
                codex_models_manager::manager::RefreshStrategy::OnlineIfUncached,
                http_client_factory,
            )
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

    async fn list_collaboration_modes(
        models_manager: SharedModelsManager,
        params: CollaborationModeListParams,
    ) -> Result<CollaborationModeListResponse, JSONRPCErrorError> {
        let CollaborationModeListParams {} = params;
        let items = models_manager
            .list_collaboration_modes()
            .into_iter()
            .map(Into::into)
            .collect();
        let response = CollaborationModeListResponse { data: items };
        Ok(response)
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
                self.config_manager
                    .load_latest_config_for_thread(thread_config.as_ref())
                    .await
                    .map_config_load_error()?
            }
            None => self.load_latest_config(/*fallback_cwd*/ None).await?,
        };
        let auth = self.auth_manager.auth().await;
        let workspace_codex_plugins_enabled = workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await;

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
                    enabled: config.features.enabled(spec.id)
                        && (workspace_codex_plugins_enabled
                            || !matches!(spec.id, Feature::Apps | Feature::Plugins)),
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
        let config_layer_stack = match cwd {
            Some(cwd) => {
                let cwd = PathBuf::from(cwd);
                let (_, config_layer_stack) = self
                    .resolve_cwd_config(&cwd)
                    .await?;
                config_layer_stack
            }
            None => self
                .config_manager
                .load_config_layers(/*cwd*/ None)
                .await
                .map_config_load_error()?,
        };
        let profiles = permission_profile_catalog(&config_layer_stack)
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

    async fn skills_list_response(
        &self,
        params: SkillsListParams,
        include_skill: impl Fn(&codex_core::skills::SkillMetadata) -> bool + Sync,
    ) -> Result<SkillsListResponse, JSONRPCErrorError> {
        let SkillsListParams { cwds, force_reload } = params;
        let cwds = if cwds.is_empty() {
            vec![self.config.cwd.to_path_buf()]
        } else {
            cwds
        };

        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let auth = self.auth_manager.auth().await;
        let workspace_codex_plugins_enabled = workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await;
        let skills_service = self.thread_manager.skills_service();
        if force_reload {
            // One generation fence per RPC, before parallel cwd loads.
            skills_service.clear_cache();
        }
        let skill_snapshot_generation = skills_service.snapshot_generation();
        let plugin_discovery_generation = skills_service.reusable_snapshot_generation();
        let plugins_manager = self.thread_manager.plugins_manager();
        let fs = self
            .thread_manager
            .environment_manager()
            .default_environment()
            .map(|environment| environment.get_filesystem());
        // Use the same lexical cwd resolution as discovery. Filesystem aliases
        // such as symlinks can still have different project config.
        let mut groups: Vec<(_, Vec<_>)> = Vec::new();
        let mut group_indices = HashMap::new();
        let mut data = Vec::with_capacity(cwds.len());
        for (index, cwd) in cwds.into_iter().enumerate() {
            match AbsolutePathBuf::relative_to_current_dir(&cwd) {
                Ok(cwd_abs) => {
                    let group_index = *group_indices.entry(cwd_abs.clone()).or_insert_with(|| {
                        let group_index = groups.len();
                        groups.push((cwd_abs, Vec::new()));
                        group_index
                    });
                    groups[group_index].1.push((index, cwd));
                }
                Err(error) => data.push(skills_list_error(index, cwd, error.to_string())),
            }
        }
        let mut data = futures::stream::iter(groups)
            .map(|(cwd_abs, requested)| {
                let config = &config;
                let fs = fs.clone();
                let plugins_manager = &plugins_manager;
                let skills_service = &skills_service;
                let include_skill = &include_skill;
                async move {
                    let outcome = async {
                        let config_layer_stack = self
                            .config_manager
                            .load_config_layers_for_cwd(cwd_abs.clone())
                            .await
                            .map_config_load_error()
                            .map_err(|error| error.message)?;
                        let (effective_skill_roots, plugin_skill_snapshots) = if workspace_codex_plugins_enabled {
                            // The discovery stack belongs to this cwd; its feature
                            // gates must not come from the server process's project.
                            let cwd_features = (|| -> Result<_, String> {
                                let effective = config_layer_stack.effective_config();
                                let feature_config = codex_config::config_toml::ConfigToml {
                                    features: effective.get("features").cloned()
                                        .map(toml::Value::try_into).transpose()
                                        .map_err(|err| format!("invalid configuration features: {err}"))?,
                                    ..Default::default()
                                };
                                let mut features = codex_core::config::resolve_configured_features(
                                    &feature_config,
                                    config_layer_stack.requirements().feature_requirements.as_ref(),
                                ).map_err(|err| err.to_string())?;
                                self.config_manager.apply_runtime_feature_enablement_to_features(
                                    &mut features, &config_layer_stack,
                                );
                                Ok(features)
                            })();
                            let features = cwd_features?;
                            let mut plugins_input = config.plugins_config_input();
                            plugins_input.plugins_enabled = features.enabled(Feature::Plugins);
                            plugins_input.remote_plugin_enabled = features.enabled(Feature::RemotePlugin);
                            plugins_manager
                                .effective_skill_roots_with_snapshots_for_layer_stack(
                                    &config_layer_stack,
                                    &plugins_input,
                                    plugin_discovery_generation,
                                )
                                .await
                        } else {
                            (Vec::new(), None)
                        };
                        let skills_input = codex_core::skills::SkillsLoadInput::new(
                            cwd_abs.clone(),
                            effective_skill_roots,
                            config_layer_stack,
                            config.bundled_skills_enabled(),
                        );
                        let snapshot = skills_service
                            // The RPC already fenced both cache tiers once, before parallel loads.
                            .snapshot_for_cwd_with_plugin_skill_preload(
                                &skills_input,
                                false,
                                fs,
                                plugin_skill_snapshots.as_ref().map(|snapshots| {
                                    (skill_snapshot_generation, snapshots)
                                }),
                            )
                            .await;
                        let outcome = snapshot.outcome();
                        let skills = skills_to_info(
                            outcome.skills.iter().filter(|skill| include_skill(skill)),
                            &outcome.disabled_paths,
                        );
                        Ok::<_, String>((skills, errors_to_info(&outcome.errors)))
                    }
                    .await;
                    let entry = |(index, cwd), outcome| match outcome {
                        Ok((skills, errors)) => (
                            index,
                            codex_app_server_protocol_types::SkillsListEntry { cwd, skills, errors },
                        ),
                        Err(message) => skills_list_error(index, cwd, message),
                    };
                    // Preserve the original cwd spelling and one entry per input.
                    // Move the result for the first input; clone only for aliases.
                    let mut requested = requested.into_iter();
                    let first = requested.next().expect("each discovery job has a cwd");
                    let mut entries = Vec::with_capacity(requested.len() + 1);
                    entries.extend(requested.map(|cwd| entry(cwd, outcome.clone())));
                    entries.push(entry(first, outcome));
                    entries
                }
            })
            .buffer_unordered(SKILLS_LIST_CWD_CONCURRENCY)
            .fold(data, |mut data, entries| async {
                data.extend(entries);
                data
            })
            .await;
        data.sort_unstable_by_key(|(index, _)| *index);
        let data = data.into_iter().map(|(_, entry)| entry).collect();
        Ok(SkillsListResponse { data })
    }

    async fn skills_extra_roots_set_response(
        &self,
        params: SkillsExtraRootsSetParams,
    ) -> Result<SkillsExtraRootsSetResponse, JSONRPCErrorError> {
        let SkillsExtraRootsSetParams { extra_roots } = params;
        self.skills_watcher
            .set_runtime_extra_roots(extra_roots)
            .await
            .map_err(internal_error)?;
        self.outgoing
            .send_server_notification(ServerNotification::SkillsChanged(
                codex_app_server_protocol_types::SkillsChangedNotification {},
            ))
            .await;
        Ok(SkillsExtraRootsSetResponse {})
    }

    /// Handle `hooks/list` by resolving hooks for each requested cwd.
    async fn hooks_list_response(
        &self,
        params: HooksListParams,
        observation_id: Option<&str>,
    ) -> Result<HooksListResponse, JSONRPCErrorError> {
        let HooksListParams { cwds } = params;
        let default_cwd = cwds.is_empty();
        let cwds = if default_cwd {
            vec![self.config.cwd.to_path_buf()]
        } else {
            cwds
        };

        let fallback_operation = (observation_id.is_none() && observations::enabled())
            .then(|| uuid::Uuid::now_v7().to_string());
        let operation = observation_id.or(fallback_operation.as_deref());
        let request_span = operation.map(|id| {
            observations::Span::start(
                "hooks_list",
                "",
                "",
                id,
                serde_json::json!({ "cwd_count": cwds.len(), "default_cwd": default_cwd }),
            )
        });
        let auth_span = hooks_list_phase(operation, "hooks_list_auth", None);
        let auth = self.auth_manager.auth().await;
        finish_hooks_list_phase(auth_span, "completed");
        let plugins_manager = self.thread_manager.plugins_manager();
        let jobs = cwds.into_iter().enumerate().map(|(cwd_index, cwd)| {
            let auth = &auth;
            let plugins_manager = &plugins_manager;
            let phase = move |kind: &'static str| hooks_list_phase(operation, kind, Some(cwd_index));
            async move {
                let config_span = phase("hooks_list_config");
                let config = self
                    .config_manager
                    .load_for_cwd(
                        /*request_overrides*/ None,
                        ConfigOverrides::default(),
                        Some(cwd.clone()),
                    )
                    .await;
                finish_hooks_list_phase(config_span, if config.is_ok() { "ok" } else { "error" });
                let config = match config {
                    Ok(config) => config,
                    Err(err) => {
                        let error_path = cwd.clone();
                        return codex_app_server_protocol_types::HooksListEntry {
                            cwd,
                            hooks: Vec::new(),
                            warnings: Vec::new(),
                            errors: vec![codex_app_server_protocol_types::HookErrorInfo {
                                path: error_path,
                                message: err.to_string(),
                            }],
                        };
                    }
                };
                let plugins_enabled =
                    hooks_list_plugins_allowed(config.features.enabled(Feature::Plugins), async {
                        let workspace_span = phase("hooks_list_workspace_policy");
                        let allowed = workspace_codex_plugins_enabled(
                            &config,
                            auth.as_ref(),
                            Some(&self.workspace_settings_cache),
                        )
                        .await;
                        finish_hooks_list_phase(
                            workspace_span,
                            if allowed { "allowed" } else { "denied" },
                        );
                        allowed
                    })
                    .await;
                let plugin_hooks = if plugins_enabled {
                    let plugins_span = phase("hooks_list_plugins");
                    let plugins_input = config.plugins_config_input();
                    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
                    let hook_outcome = codex_core_plugins::PluginHookLoadOutcome {
                        hook_sources: plugin_outcome.effective_plugin_hook_sources(),
                        hook_load_warnings: plugin_outcome.effective_plugin_hook_warnings(),
                    };
                    finish_hooks_list_phase(plugins_span, "completed");
                    hook_outcome
                } else {
                    codex_core_plugins::PluginHookLoadOutcome::default()
                };
                let hooks_config = codex_hooks::HooksConfig {
                    feature_enabled: config.features.enabled(Feature::CodexHooks),
                    bypass_hook_trust: config.bypass_hook_trust,
                    config_layer_stack: Some(config.config_layer_stack.as_ref().clone()),
                    plugin_hook_sources: plugin_hooks.hook_sources,
                    plugin_hook_load_warnings: plugin_hooks.hook_load_warnings,
                    ..Default::default()
                };
                let discovery_wait_span = phase("hooks_list_discovery_wait");
                let discovery_operation = operation.map(str::to_owned);
                // Include blocking-pool queue time. Dropping this request also
                // stops queued work and cooperatively cancels bundle traversal.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
                let discovery = tokio::task::spawn_blocking(move || {
                    let discovery_span = hooks_list_phase(
                        discovery_operation.as_deref(),
                        "hooks_list_discovery",
                        Some(cwd_index),
                    );
                    let hooks = codex_hooks::list_hooks_cancellable(hooks_config, &|| {
                        cancelled.is_closed() || tokio::time::Instant::now() >= deadline
                    });
                    finish_hooks_list_phase(
                        discovery_span,
                        if hooks.is_some() { "completed" } else { "cancelled" },
                    );
                    hooks
                });
                let (hooks, outcome) = match tokio::time::timeout_at(deadline, discovery).await {
                    Ok(Ok(Some(hooks))) => (Ok(hooks), "ok"),
                    Ok(Err(err)) => (Err(format!("hook discovery task failed: {err}")), "join_error"),
                    Ok(Ok(None)) | Err(_) => (Err("hook discovery timed out".to_owned()), "timed_out"),
                };
                finish_hooks_list_phase(discovery_wait_span, outcome);
                let hooks = match hooks {
                    Ok(hooks) => hooks,
                    Err(message) => {
                        return codex_app_server_protocol_types::HooksListEntry {
                            errors: vec![codex_app_server_protocol_types::HookErrorInfo {
                                path: cwd.clone(),
                                message,
                            }],
                            cwd,
                            hooks: Vec::new(),
                            warnings: Vec::new(),
                        };
                    }
                };
                codex_app_server_protocol_types::HooksListEntry {
                    cwd,
                    hooks: hooks_to_info(&hooks.hooks),
                    warnings: hooks.warnings,
                    errors: Vec::new(),
                }
            }
        });
        let data = collect_hook_entries(jobs).await;
        finish_hooks_list_phase(request_span, "assembled");
        Ok(HooksListResponse { data })
    }

    async fn skills_config_write_response_inner(
        &self,
        params: SkillsConfigWriteParams,
    ) -> Result<SkillsConfigWriteResponse, JSONRPCErrorError> {
        let SkillsConfigWriteParams {
            path,
            name,
            enabled,
        } = params;
        let selected_name = name.as_deref().map(str::trim);
        let edit = match (path.as_ref(), selected_name) {
            (Some(path), None) => ConfigEdit::SetSkillConfig {
                path: path.to_path_buf(),
                enabled,
            },
            (None, Some(name)) if !name.is_empty() => ConfigEdit::SetSkillConfigByName {
                name: name.to_owned(),
                enabled,
            },
            _ => {
                return Err(invalid_params(
                    "skills/config/write requires exactly one of path or name",
                ));
            }
        };
        let edits = vec![edit];
        ConfigEditsBuilder::for_config(&self.config)
            .with_edits(edits)
            .apply()
            .await
            .map_err(|err| internal_error(format!("failed to update skill settings: {err}")))?;
        // Writing a lower-precedence setting does not establish effective policy.
        self.config_manager.invalidate_load_cache();
        self.thread_manager.plugins_manager().clear_cache();
        self.thread_manager.skills_service().clear_cache();
        let canonical_path = match path.clone() {
            // Keep AbsolutePathBuf's platform-specific canonicalization and
            // fall back to the original path if resolution fails.
            Some(path) => tokio::task::spawn_blocking(move || path.canonicalize().ok())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        // A path can identify a project outside the server cwd; a name alone cannot.
        let cwd = path
            .as_ref()
            .and_then(skill_project_cwd)
            .or_else(|| canonical_path.as_ref().and_then(skill_project_cwd));
        let cwds = match cwd {
            Some(cwd) if cwd != self.config.cwd => {
                vec![self.config.cwd.to_path_buf(), cwd.into_path_buf()]
            }
            _ => Vec::new(),
        };
        let reloaded = self
            .skills_list_response(
                SkillsListParams {
                    cwds,
                    force_reload: false,
                },
                |skill| {
                    path.as_ref() == Some(&skill.path_to_skills_md)
                        || canonical_path.as_ref() == Some(&skill.path_to_skills_md)
                        || selected_name.is_some_and(|name| skill.name == name)
                },
            )
            .await
            .map_err(|mut error| {
                let data = error.data.get_or_insert_with(|| serde_json::json!({}));
                if let Some(object) = data.as_object_mut() {
                    object.insert("configurationCommitted".to_string(), serde_json::json!(true));
                }
                error
            })?;
        let mut matching = reloaded.data.iter().flat_map(|entry| &entry.skills);
        let partial_error = || {
            let mut error = internal_error("skill setting saved, but its effective state is unavailable or differs across sources");
            error.data = Some(serde_json::json!({"reason": "effectiveSkillStateUnavailable", "configurationCommitted": true}));
            error
        };
        let effective_enabled = matching.next().ok_or_else(partial_error)?.enabled;
        if matching.any(|skill| skill.enabled != effective_enabled) {
            return Err(partial_error());
        }
        Ok(SkillsConfigWriteResponse { effective_enabled })
    }
}

// Use the directory that owns the skill root, not the skill's own directory.
fn skill_project_cwd(path: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
    let matches = |name: &std::ffi::OsStr, expected: &str| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(expected)
        } else {
            name == expected
        }
    };
    path.ancestors().skip(1).find_map(|ancestor| {
        if !matches(ancestor.file_name()?, "skills") {
            return None;
        }
        let root_owner = ancestor.parent()?;
        let name = root_owner.file_name()?;
        if matches(name, ".agents") || matches(name, ".codex") {
            root_owner.parent()
        } else {
            None
        }
    })
}

async fn hooks_list_plugins_allowed(
    plugins_enabled: bool,
    workspace_policy: impl std::future::Future<Output = bool>,
) -> bool {
    // A disabled local feature cannot use plugins, so a workspace lookup
    // (including a cold remote refresh) cannot affect hook discovery.
    plugins_enabled && workspace_policy.await
}

fn hooks_list_phase(
    operation: Option<&str>,
    kind: &str,
    cwd_index: Option<usize>,
) -> Option<observations::Span> {
    operation.map(|id| {
        observations::Span::start(kind, "", "", id, serde_json::json!({ "cwd_index": cwd_index }))
    })
}

fn finish_hooks_list_phase(span: Option<observations::Span>, outcome: &str) {
    if let Some(span) = span {
        span.finish(outcome, serde_json::Value::Null);
    }
}

// Free completed slots immediately; response ordering is restored only after
// every directory has been inspected, including entries containing errors.
async fn collect_hook_entries<'a, T, I, F>(jobs: I) -> Vec<T>
where
    T: Send + 'a,
    I: IntoIterator<Item = F>,
    I::IntoIter: Send,
    F: std::future::Future<Output = T> + Send + 'a,
{
    let mut jobs = jobs.into_iter().enumerate();
    let mut pending =
        futures::stream::FuturesUnordered::<futures::future::BoxFuture<'a, (usize, T)>>::new();
    let mut entries = Vec::new();
    loop {
        // Erase each admitted future without retaining a higher-ranked map
        // adapter across await. At most the concurrency limit is allocated.
        while pending.len() < SKILLS_LIST_CWD_CONCURRENCY {
            let Some((index, job)) = jobs.next() else {
                break;
            };
            pending.push(Box::pin(async move { (index, job.await) }));
        }
        let Some(entry) = pending.next().await else {
            break;
        };
        entries.push(entry);
    }
    entries.sort_unstable_by_key(|(index, _)| *index);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

#[cfg(test)]
mod tests {
    use super::hooks_list_plugins_allowed;

    #[tokio::test]
    async fn hooks_list_skips_workspace_policy_only_when_plugins_are_disabled() {
        assert!(
            !hooks_list_plugins_allowed(false, async {
                panic!("disabled plugins must not reach the workspace policy");
            })
            .await
        );
        assert!(hooks_list_plugins_allowed(true, async { true }).await);
        assert!(!hooks_list_plugins_allowed(true, async { false }).await);
    }
}
