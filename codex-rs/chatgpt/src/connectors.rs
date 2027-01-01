//! Authenticated connector directory reads and plugin metadata projection.

use std::collections::HashMap;

use codex_backend_client::Client;
use codex_backend_client::backend_request_url;
use codex_connectors::AppInfo;
use codex_connectors::ConnectorDirectoryCacheContext;
use codex_connectors::DirectoryListResponse;
use codex_connectors::merge::merge_plugin_connectors;
use codex_core::config::Config;
use codex_core_plugins::chatgpt_account_scope;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::default_client::create_client_pool;
use codex_plugin::AppConnectorId;

pub(crate) const AUTH_UNAVAILABLE: &str = "ChatGPT auth not available";

pub async fn list_cached_connector_directory(config: &Config) -> Option<Vec<AppInfo>> {
    let auth_manager =
        AuthManager::shared_from_config(config).await;
    let auth = auth_manager.auth().await?;
    let cache_context = connector_directory_cache_context(config, &auth);
    let connectors = codex_connectors::cached_directory_connectors_async(cache_context).await?;
    Some(merge_directory_and_plugin_connectors(
        connectors,
        &[],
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
        .ok_or_else(|| anyhow::anyhow!(AUTH_UNAVAILABLE))?;
    let http_clients = create_client_pool();
    let chatgpt_base_url = config.chatgpt_base_url.clone();
    let cache_context = connector_directory_cache_context(config, &auth);
    let connectors = codex_connectors::list_connector_directory_with_budget(
        cache_context,
        move |path, mut budget| {
            let auth = auth.clone();
            let auth_manager = auth_manager.clone();
            let http_clients = http_clients.clone();
            let chatgpt_base_url = chatgpt_base_url.clone();
            async move {
                let url = backend_request_url(&chatgpt_base_url, &path)?;
                Client::get_json_page_with_recovery::<DirectoryListResponse>(
                    &url,
                    &auth,
                    Some(&auth_manager),
                    &http_clients,
                    budget.deadline,
                    |bytes| budget.consume(bytes),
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
        chatgpt_account_scope(&config.chatgpt_base_url, Some(auth)),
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
