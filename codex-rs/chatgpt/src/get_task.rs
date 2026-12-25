use std::time::Duration;

use crate::connectors::AUTH_UNAVAILABLE;
use codex_backend_client::get_json_with_recovery;
use codex_backend_client::task_details_url;
use codex_core::config::Config;
use codex_http_client::ClientRouteClass;
use codex_login::AuthManager;
use codex_login::default_client::create_client_pool;

/// Task details as modeled for `codex cloud`, so `codex apply` finds the same diff.
pub use codex_backend_client::CodeTaskDetailsResponse as GetTaskResponse;

pub(crate) async fn get_task(config: &Config, task_id: String) -> anyhow::Result<GetTaskResponse> {
    let url = task_details_url(&config.chatgpt_base_url, &task_id)?;
    let auth_manager =
        AuthManager::shared_from_config(config).await;
    let auth = auth_manager
        .auth()
        .await
        .ok_or_else(|| anyhow::anyhow!(AUTH_UNAVAILABLE))?;
    let http_clients = create_client_pool(config.http_client_factory(), ClientRouteClass::Api);
    let details: GetTaskResponse = get_json_with_recovery(
        &url,
        &auth,
        Some(&auth_manager),
        &http_clients,
        Duration::from_secs(60),
    )
    .await?;
    details.validate_task_id(&task_id)?;
    Ok(details)
}

