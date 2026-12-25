//! Owns listing the shares an account created.

use std::collections::BTreeMap;
use std::path::Path;

use codex_login::CodexAuth;
use tracing::warn;

use super::local_paths;
use super::super::*;
use super::super::transport::fetch_created_workspace_plugins_with_client;

pub async fn list_remote_plugin_shares(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
) -> Result<Vec<RemotePluginShareSummary>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    let created_plugins = fetch_created_workspace_plugins_with_client(client, config, auth).await?;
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
