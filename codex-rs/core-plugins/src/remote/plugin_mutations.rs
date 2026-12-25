//! Owns installing or uninstalling a plugin on the account.

use std::path::PathBuf;

use codex_login::CodexAuth;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::prompt_safe_plugin_description;

use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginInstallResult;
use crate::remote::RemotePluginMutationResponse;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::RemotePluginUninstallTarget;
use crate::remote::plugin::fetch_plugin_detail;
use crate::remote::plugin::remote_app_declarations;
use crate::remote::remote_plugin_canonical_marketplace_name;
use crate::remote::transport::authenticated_request;
use crate::remote::transport::ensure_chatgpt_auth;
use crate::remote::transport::remote_plugin_service_url;
use crate::remote::transport::send_and_decode;
use crate::store::PluginStore;

pub async fn install_remote_plugin(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    _marketplace_name: &str,
    plugin_id: &str,
    install_attempt_id: Option<&str>,
) -> Result<RemotePluginInstallResult, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    // Remote plugin IDs uniquely identify remote plugins, so the caller-provided
    // marketplace name is not validated before sending the install mutation.

    let url = remote_plugin_service_url(config, &["ps", "plugins", plugin_id, "install"])?;
    let client = &config.http_clients;
    let request = authenticated_request(
        client
            .post(&url)
            .query(&[("includeAppsNeedingAuth", "true")]),
        auth,
    );
    let request = match install_attempt_id {
        Some(id) => request.json(&serde_json::json!({ "install_attempt_id": id })),
        None => request,
    };
    let response: RemotePluginMutationResponse = send_and_decode(request, &url).await?;
    if response.id != plugin_id {
        return Err(RemotePluginCatalogError::UnexpectedPluginId {
            expected: plugin_id.to_string(),
            actual: response.id,
        });
    }
    if !response.enabled {
        return Err(RemotePluginCatalogError::UnexpectedEnabledState {
            plugin_id: plugin_id.to_string(),
            expected_enabled: true,
            actual_enabled: response.enabled,
        });
    }

    Ok(RemotePluginInstallResult {
        app_ids_needing_auth: response.app_ids_needing_auth,
    })
}

pub async fn resolve_remote_plugin_uninstall_target(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    remote_plugin_id: &str,
) -> Result<RemotePluginUninstallTarget, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let plugin = fetch_plugin_detail(
        config,
        auth,
        remote_plugin_id,
        /*include_download_urls*/ false,
    )
    .await?;
    let marketplace_name = remote_plugin_canonical_marketplace_name(&plugin)?.to_string();
    let plugin_id = PluginId::new(plugin.name.clone(), marketplace_name).map_err(|err| {
        RemotePluginCatalogError::UnexpectedResponse(format!(
            "invalid local plugin id for remote plugin `{}`: {err}",
            plugin.id
        ))
    })?;
    let app_declarations = remote_app_declarations(&plugin);
    let mut mcp_server_names = plugin
        .release
        .mcp_servers
        .iter()
        .map(|server| server.key.clone())
        .collect::<Vec<_>>();
    mcp_server_names.sort_unstable();
    mcp_server_names.dedup();
    let fallback_capability_summary = PluginCapabilitySummary {
        config_name: plugin_id.as_key(),
        display_name: plugin.release.display_name,
        description: prompt_safe_plugin_description(Some(&plugin.release.description)),
        mcp_server_names,
        app_connector_ids: app_connector_ids_from_declarations(&app_declarations),
    };
    Ok(RemotePluginUninstallTarget {
        plugin_id,
        remote_plugin_id: plugin.id,
        fallback_capability_summary,
    })
}

pub async fn uninstall_remote_plugin(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: PathBuf,
    target: RemotePluginUninstallTarget,
) -> Result<(), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let RemotePluginUninstallTarget {
        plugin_id,
        remote_plugin_id,
        fallback_capability_summary: _,
    } = target;

    let url =
        remote_plugin_service_url(config, &["ps", "plugins", &remote_plugin_id, "uninstall"])?;
    let client = &config.http_clients;
    let request = authenticated_request(client.post(&url), auth);
    let response: RemotePluginMutationResponse = send_and_decode(request, &url).await?;
    if response.id != remote_plugin_id {
        return Err(RemotePluginCatalogError::UnexpectedPluginId {
            expected: remote_plugin_id,
            actual: response.id,
        });
    }
    if response.enabled {
        return Err(RemotePluginCatalogError::UnexpectedEnabledState {
            plugin_id: response.id,
            expected_enabled: false,
            actual_enabled: response.enabled,
        });
    }

    tokio::task::spawn_blocking(move || {
        remove_remote_plugin_cache(codex_home, plugin_id, remote_plugin_id)
    })
    .await
    .map_err(|err| {
        RemotePluginCatalogError::CacheRemove(format!(
            "failed to join remote plugin cache removal task: {err}"
        ))
    })?
    .map_err(RemotePluginCatalogError::CacheRemove)?;

    Ok(())
}

fn remove_remote_plugin_cache(
    codex_home: PathBuf,
    plugin_id: PluginId,
    remote_plugin_id: String,
) -> Result<(), String> {
    let store = PluginStore::try_new(codex_home)
        .map_err(|err| format!("failed to resolve remote plugin cache root: {err}"))?;
    let plugin_cache_root = store.plugin_base_root(&plugin_id);
    store.uninstall_remote(&plugin_id, &remote_plugin_id).map_err(|err| {
        format!(
            "failed to remove remote plugin cache entry {}: {err}",
            plugin_cache_root.display()
        )
    })
}
