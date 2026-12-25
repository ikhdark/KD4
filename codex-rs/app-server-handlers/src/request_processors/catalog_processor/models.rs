//! Owns model/list with its catalog-bound cursors.

use codex_core::build_models_manager;
use codex_models_manager::manager::SharedModelsManager;

use super::CatalogRequestProcessor;
use super::catalog_page_size;
use super::super::AbsolutePathBuf;
use super::super::Arc;
use super::super::ClientResponsePayload;
use super::super::JSONRPCErrorError;
use super::super::ModelListParams;
use super::super::ModelListResponse;
use super::super::Result;
use super::super::internal_error;
use super::super::invalid_request;
use super::super::load_latest_config;

const MODEL_CURSOR_PREFIX: &str = "v1:";

pub(super) struct CurrentCatalog {
    codex_home: AbsolutePathBuf,
    http_clients: codex_http_client::HttpClientFactory,
    manager: SharedModelsManager,
    _worker: crate::models_refresh_worker::ModelsRefreshWorker,
}

pub(super) struct ModelPaginationState {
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

    pub(super) fn cursor(&self, hidden: bool, index: usize) -> String {
        format!(
            "{MODEL_CURSOR_PREFIX}{}:{}:{}:{index}",
            self.nonce,
            self.generation,
            u8::from(hidden)
        )
    }

    pub(super) fn start(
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
            "{MODEL_CURSOR_PREFIX}{}:{}:{}:",
            self.nonce,
            self.generation,
            u8::from(hidden)
        );
        let Some(index) = cursor.strip_prefix(&prefix) else {
            if cursor.starts_with(MODEL_CURSOR_PREFIX) || cursor.parse::<usize>().is_ok() {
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
    pub(crate) async fn model_list(
        &self,
        params: ModelListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let config = load_latest_config(&self.config_manager, None).await?;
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
}
