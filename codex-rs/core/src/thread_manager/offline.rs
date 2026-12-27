//! Installing an offline driver, with a model catalog that no service has to list.

use std::sync::Arc;

use codex_http_client::HttpClientFactory;
use codex_models_manager::manager::ModelsEndpointClient;
use codex_models_manager::manager::ModelsEndpointFuture;
use codex_models_manager::manager::ModelsFetchResult;
use codex_models_manager::manager::OpenAiModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::openai_models::ModelInfo;

use super::ThreadManager;
use crate::config::Config;
use crate::offline_driver::OfflineDriver;

const OFFLINE_CATALOG_IDENTITY: &str = "offline-driver";

#[derive(Debug)]
struct OfflineCatalog(Vec<ModelInfo>);

impl ModelsEndpointClient for OfflineCatalog {
    fn prepare_auth(&self) -> ModelsEndpointFuture<'_, CodexResult<()>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn list_models_for_identity<'a>(
        &'a self,
        _client_version: &'a str,
        _http_client_factory: HttpClientFactory,
        _etag: Option<&'a str>,
        _expected_identity: &'a str,
    ) -> ModelsEndpointFuture<'a, CodexResult<ModelsFetchResult>> {
        Box::pin(std::future::ready(Ok(ModelsFetchResult::Modified {
            models: self.0.clone(),
            etag: None,
        })))
    }
}

impl ThreadManager {
    /// Replace the model service of a manager that has not started a thread yet.
    pub fn with_offline_driver(
        mut self,
        config: &Config,
        driver: OfflineDriver,
    ) -> CodexResult<Self> {
        let state = Arc::get_mut(&mut self.state).ok_or_else(|| {
            CodexErr::Fatal("an offline driver must be installed before the first thread".into())
        })?;
        state.models_manager = Arc::new(OpenAiModelsManager::new(
            config.codex_home.to_path_buf(),
            Arc::new(OfflineCatalog(driver.catalog.clone())),
            Arc::new(|| OFFLINE_CATALOG_IDENTITY.to_string()),
        ));
        state.offline_driver = Some(driver);
        Ok(self)
    }
}
