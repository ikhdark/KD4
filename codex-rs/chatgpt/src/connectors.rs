use std::collections::HashMap;
use std::time::Duration;

use crate::chatgpt_client::chatgpt_get_request;
use crate::chatgpt_client::chatgpt_http_clients;

use codex_backend_client::backend_request_url;
use codex_connectors::AppInfo;
use codex_connectors::ConnectorDirectoryCacheContext;
use codex_connectors::ConnectorDirectoryCacheKey;
use codex_connectors::DirectoryListResponse;
use codex_connectors::merge::merge_plugin_connectors;
use codex_core::config::Config;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_plugin::AppConnectorId;

const DIRECTORY_CONNECTORS_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn list_cached_connector_directory(
    config: &Config,
    plugin_apps: &[AppConnectorId],
) -> Option<Vec<AppInfo>> {
    let auth_manager =
        AuthManager::shared_from_config(config).await;
    let auth = auth_manager.auth().await?;
    let cache_context = connector_directory_cache_context(config, &auth);
    let connectors = codex_connectors::cached_directory_connectors_async(cache_context).await?;
    Some(merge_directory_and_plugin_connectors(
        connectors,
        plugin_apps,
    ))
}

pub async fn list_connector_directory(
    config: &Config,
    plugin_apps: &[AppConnectorId],
) -> anyhow::Result<Vec<AppInfo>> {
    let auth_manager =
        AuthManager::shared_from_config(config).await;
    let auth = auth_manager
        .auth()
        .await
        .ok_or_else(|| anyhow::anyhow!("ChatGPT auth not available"))?;
    let http_clients = chatgpt_http_clients(config);
    let chatgpt_base_url = config.chatgpt_base_url.clone();
    let cache_context = connector_directory_cache_context(config, &auth);
    let connectors = codex_connectors::list_connector_directory(
        cache_context,
        move |path| {
            let auth = auth.clone();
            let auth_manager = auth_manager.clone();
            let http_clients = http_clients.clone();
            let chatgpt_base_url = chatgpt_base_url.clone();
            async move {
                let url = backend_request_url(&chatgpt_base_url, &path)?;
                chatgpt_get_request::<DirectoryListResponse>(
                    &url,
                    &auth,
                    Some(&auth_manager),
                    &http_clients,
                    DIRECTORY_CONNECTORS_TIMEOUT,
                )
                .await
            }
        },
    )
    .await?;
    Ok(merge_directory_and_plugin_connectors(connectors, plugin_apps))
}

fn connector_directory_cache_context(
    config: &Config,
    auth: &CodexAuth,
) -> ConnectorDirectoryCacheContext {
    ConnectorDirectoryCacheContext::new(
        config.codex_home.to_path_buf(),
        ConnectorDirectoryCacheKey::new(
            config.chatgpt_base_url.clone(),
            auth.get_account_id(),
            auth.get_chatgpt_user_id(),
            auth.is_workspace_account(),
        ),
    )
}

fn merge_directory_and_plugin_connectors(
    connectors: Vec<AppInfo>,
    plugin_apps: &[AppConnectorId],
) -> Vec<AppInfo> {
    merge_plugin_connectors(
        connectors,
        plugin_apps
            .iter()
            .map(|connector_id| connector_id.0.clone()),
    )
}

pub fn connectors_for_plugin_apps(
    connectors: Vec<AppInfo>,
    plugin_apps: &[AppConnectorId],
) -> Vec<AppInfo> {
    let connectors = merge_directory_and_plugin_connectors(connectors, plugin_apps);
    let mut connectors_by_id = connectors
        .into_iter()
        .map(|connector| (connector.id.clone(), connector))
        .collect::<HashMap<_, _>>();

    plugin_apps
        .iter()
        .filter_map(|connector_id| codex_connectors::canonical_connector_id(&connector_id.0))
        .filter_map(|connector_id| connectors_by_id.remove(connector_id))
        .collect()
}
