//! Listing features, permission profiles, collaboration modes from the current configuration.

mod hooks;
mod models;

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
use super::Path;
use super::PathBuf;
use super::PermissionProfileListParams;
use super::PermissionProfileListResponse;
use super::PermissionProfileSummary;
use super::Result;
use super::Stage;
use super::ThreadManager;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::load_catalog_config;
use super::workspace_settings;
use codex_core::config::permission_profile_catalog;
use codex_models_manager::manager::SharedModelsManager;
use sha2::Digest;
use models::CurrentCatalog;
use models::ModelPaginationState;

fn catalog_page_size(limit: Option<u32>) -> usize {
    limit.unwrap_or(100).clamp(1, 1_000) as usize
}

#[derive(Clone)]
pub(crate) struct CatalogRequestProcessor {
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) models_manager: SharedModelsManager,
    pub(super) config: Arc<Config>,
    pub(super) config_manager: ConfigManager,
    pub(super) workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    current_catalogs: Arc<std::sync::Mutex<Vec<CurrentCatalog>>>,
    pagination: Arc<std::sync::Mutex<ModelPaginationState>>,
}

impl CatalogRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config: Arc<Config>,
        config_manager: ConfigManager,
        workspace_settings_cache: Arc<workspace_settings::WorkspaceSettingsCache>,
    ) -> Self {
        let models_manager = thread_manager.get_models_manager();
        Self {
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

        let (config, active) = load_catalog_config(
            &self.config_manager,
            &self.thread_manager,
            thread_id.as_deref(),
        )
        .await?;
        let data = codex_features::user_settable_features()
            .skip(start)
            .take(end - start)
            .filter_map(|spec| {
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
                    Stage::Internal => return None,
                };

                Some(ApiExperimentalFeature {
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
                })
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
