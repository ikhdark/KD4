//! Owns listing the shares an account created.

use std::collections::BTreeMap;
use std::path::Path;

use codex_http_client::RouteAwareClientPool;
use codex_login::CodexAuth;
use tracing::warn;

use super::local_paths;
use super::super::*;

pub async fn list_remote_plugin_shares(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
) -> Result<Vec<RemotePluginShareSummary>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    let created_plugins = fetch_created_workspace_plugins(client, config, auth).await?;
    if created_plugins.is_empty() {
        return Ok(Vec::new());
    }

    let home = codex_home.to_path_buf();
    let mapping_read =
        tokio::task::spawn_blocking(move || local_paths::load_plugin_share_local_paths(&home));
    // The mapping enriches the authoritative remote listing but is not required.
    let installed_by_id = fetch_installed_plugins_for_scope_with_client(
        client,
        config,
        auth,
        RemotePluginScope::Workspace,
    )
    .await?
    .into_iter()
    .map(|plugin| (plugin.plugin.id.clone(), plugin))
    .collect::<BTreeMap<_, _>>();
    let local_plugin_paths = match mapping_read.await {
        Ok(Ok(paths)) => paths,
        Ok(Err(error)) => {
            warn!(target: super::LOG_TARGET, "ignoring unavailable plugin share local path mapping: {error}");
            BTreeMap::new()
        }
        Err(error) => {
            warn!(target: super::LOG_TARGET, "plugin share local path mapping read did not complete: {error}");
            BTreeMap::new()
        }
    };

    created_plugins
        .into_iter()
        .map(|plugin| {
            let summary = build_remote_plugin_summary(&plugin, installed_by_id.get(&plugin.id))?;
            if summary
                .share_context
                .as_ref()
                .and_then(|context| context.share_principals.as_ref())
                .is_none()
            {
                return Err(RemotePluginCatalogError::UnexpectedResponse(format!(
                    "created workspace plugin `{}` did not include share_principals",
                    plugin.id
                )));
            }
            let local_plugin_path = local_plugin_paths.get(&plugin.id).cloned();
            Ok(RemotePluginShareSummary {
                summary,
                local_plugin_path,
            })
        })
        .collect()
}

async fn fetch_created_workspace_plugins(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<Vec<RemotePluginDirectoryItem>, RemotePluginCatalogError> {
    let mut plugins = Vec::new();
    let mut page_token = None;
    let mut seen_page_tokens = HashSet::new();
    for _ in 0..MAX_REMOTE_PLUGIN_LIST_PAGES {
        let response =
            get_created_workspace_plugins_page(client, config, auth, page_token.as_deref()).await?;
        plugins.extend(response.plugins);
        page_token = response.pagination.checked_next_token(&mut seen_page_tokens)?;
        if page_token.is_none() {
            return Ok(plugins);
        }
    }
    Err(RemotePluginCatalogError::UnexpectedResponse(format!(
        "remote created workspace plugin listing exceeded {MAX_REMOTE_PLUGIN_LIST_PAGES} pages"
    )))
}

async fn get_created_workspace_plugins_page(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    page_token: Option<&str>,
) -> Result<RemotePluginListResponse, RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["ps", "plugins", "workspace", "created"])?;
    let mut request = authenticated_request(client.get(&url), auth);
    request = request.query(&[("limit", REMOTE_PLUGIN_LIST_PAGE_LIMIT)]);
    if let Some(page_token) = page_token {
        request = request.query(&[("pageToken", page_token)]);
    }
    send_and_decode(request, &url).await
}
