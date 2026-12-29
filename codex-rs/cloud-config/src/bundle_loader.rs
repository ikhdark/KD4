use crate::backend::BackendBundleClient;
use crate::service::CloudConfigBundleService;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_config::CloudConfigBundleLoader;
use codex_login::AuthConfig;
use codex_login::AuthManager;
use std::path::PathBuf;
use std::sync::Arc;

pub fn cloud_config_bundle_loader(
    auth_manager: Arc<AuthManager>,
    chatgpt_base_url: String,
    codex_home: PathBuf,
) -> CloudConfigBundleLoader {
    let service = CloudConfigBundleService::new(
        auth_manager,
        Arc::new(BackendBundleClient::new(
            chatgpt_base_url,
        )),
        codex_home,
    );
    retryable_service_loader(service)
}

pub(crate) fn retryable_service_loader(
    service: CloudConfigBundleService,
) -> CloudConfigBundleLoader {
    let validity_service = service.clone();
    CloudConfigBundleLoader::retryable(move || {
        let service = service.clone();
        // Spawn at attempt creation, not first polling: admitted work remains
        // owned even if its first observer goes away.
        let task = tokio::spawn(async move { service.load_startup_bundle_with_timeout().await });
        async move {
            task.await.map_err(|err| {
                tracing::error!(error = %err, "Cloud config bundle task failed");
                CloudConfigBundleLoadError::new(
                    CloudConfigBundleLoadErrorCode::Internal,
                    /*status_code*/ None,
                    format!("cloud config bundle load failed: {err}"),
                )
            })?
        }
    })
    .with_publication_guard(move |publish| validity_service.publish_if_current(publish))
}

pub async fn cloud_config_bundle_loader_for_storage(
    codex_home: PathBuf,
    chatgpt_base_url: String,
) -> CloudConfigBundleLoader {
    let auth_manager = AuthManager::shared_from_auth_config(AuthConfig {
        codex_home: codex_home.clone(),
        openai_base_url: None,
        forced_chatgpt_workspace_id: None,
        allow_chatgpt_login: true,
    })
    .await;
    cloud_config_bundle_loader(
        auth_manager,
        chatgpt_base_url,
        codex_home,
    )
}
