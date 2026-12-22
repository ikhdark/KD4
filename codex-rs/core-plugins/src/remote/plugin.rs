use super::RemoteAppTemplate;
use super::RemotePluginCatalogError;
use super::RemotePluginDetail;
use super::RemotePluginDirectoryItem;
use super::RemotePluginInstallResult;
use super::RemotePluginMutationResponse;
use super::RemotePluginScope;
use super::RemotePluginServiceConfig;
use super::RemotePluginShareContext;
use super::RemotePluginUninstallTarget;
use super::build_remote_plugin_summary;
use super::non_empty_string;
use super::remote_plugin_canonical_marketplace_name;
use super::remote_plugin_share_context;
use super::transport::authenticated_request;
use super::transport::ensure_chatgpt_auth;
use super::transport::remote_plugin_service_url;
use super::transport::scan_installed_plugin_pages;
use super::transport::send_and_decode;
use crate::app_mcp_routing::projected_mcp_server_names;
use crate::loader::plugin_app_declarations_from_value;
use crate::store::PluginStore;
use codex_login::CodexAuth;
use codex_plugin::AppConnectorId;
use codex_plugin::AppDeclaration;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::prompt_safe_plugin_description;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::PathBuf;

pub async fn fetch_remote_plugin_detail(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    marketplace_name: &str,
    plugin_id: &str,
) -> Result<RemotePluginDetail, RemotePluginCatalogError> {
    fetch_remote_plugin_detail_with_download_url_option(
        config,
        auth,
        marketplace_name,
        plugin_id,
        /*include_download_urls*/ false,
    )
    .await
}

pub async fn fetch_remote_plugin_share_context(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    plugin_id: &str,
) -> Result<Option<RemotePluginShareContext>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let plugin = fetch_plugin_detail(
        config, auth, plugin_id, /*include_download_urls*/ false,
    )
    .await?;
    remote_plugin_share_context(&plugin)
}

pub async fn fetch_remote_plugin_detail_with_download_urls(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    marketplace_name: &str,
    plugin_id: &str,
) -> Result<RemotePluginDetail, RemotePluginCatalogError> {
    fetch_remote_plugin_detail_with_download_url_option(
        config,
        auth,
        marketplace_name,
        plugin_id,
        /*include_download_urls*/ true,
    )
    .await
}

async fn fetch_remote_plugin_detail_with_download_url_option(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    _marketplace_name: &str,
    plugin_id: &str,
    include_download_urls: bool,
) -> Result<RemotePluginDetail, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let plugin = fetch_plugin_detail(config, auth, plugin_id, include_download_urls).await?;
    let scope = plugin.scope;
    let marketplace_name = remote_plugin_canonical_marketplace_name(&plugin)?.to_string();
    // Remote plugin IDs uniquely identify remote plugins, so the caller-provided
    // marketplace name is not validated here. The backend detail response is the
    // source of truth for the plugin's actual scope/marketplace.

    build_remote_plugin_detail(config, auth, scope, marketplace_name, plugin_id, plugin).await
}

async fn build_remote_plugin_detail(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
    marketplace_name: String,
    plugin_id: &str,
    plugin: RemotePluginDirectoryItem,
) -> Result<RemotePluginDetail, RemotePluginCatalogError> {
    let installed_plugin = scan_installed_plugin_pages(
        &config.http_clients,
        config,
        auth,
        scope,
        /*include_download_urls*/ false,
        |plugins| match plugins.into_iter().find(|plugin| plugin.plugin.id == plugin_id) {
            Some(plugin) => ControlFlow::Break(plugin),
            None => ControlFlow::Continue(()),
        },
    )
    .await?;
    let mut app_declarations = remote_app_declarations(&plugin);
    let mcp_servers = plugin
        .release
        .mcp_servers
        .iter()
        .map(|server| (server.key.clone(), ()))
        .collect::<HashMap<_, _>>();
    let mcp_servers =
        projected_mcp_server_names(&mut app_declarations, mcp_servers, Some(auth.auth_mode()));
    let app_ids = app_connector_ids_from_declarations(&app_declarations)
        .into_iter()
        .map(|app_id| app_id.0)
        .collect();

    Ok(RemotePluginDetail {
        marketplace_name,
        marketplace_display_name: scope.marketplace_display_name().to_string(),
        summary: build_remote_plugin_summary(&plugin, installed_plugin.as_ref())?,
        share_url: plugin.share_url,
        description: non_empty_string(Some(&plugin.release.description)),
        release_version: plugin.release.version,
        bundle_download_url: plugin.release.bundle_download_url,
        app_manifest: plugin.release.app_manifest,
        app_ids,
        app_templates: plugin
            .release
            .app_templates
            .into_iter()
            .map(|template| RemoteAppTemplate {
                template_id: template.template_id,
                name: template.name,
                description: template.description,
                category: template.category,
                canonical_connector_id: template.canonical_connector_id,
                logo_url: template.logo_url,
                logo_url_dark: template.logo_url_dark,
                materialized_app_ids: template.materialized_app_ids,
                reason: template.reason,
            })
            .collect(),
        mcp_servers,
    })
}

fn remote_app_declarations(plugin: &RemotePluginDirectoryItem) -> Vec<AppDeclaration> {
    plugin
        .release
        .app_manifest
        .as_ref()
        .map(plugin_app_declarations_from_value)
        .unwrap_or_else(|| app_declarations_from_remote_app_ids(&plugin.release.app_ids))
}

fn app_declarations_from_remote_app_ids(app_ids: &[String]) -> Vec<AppDeclaration> {
    app_ids
        .iter()
        .map(|app_id| AppDeclaration {
            name: app_id.clone(),
            connector_id: AppConnectorId(app_id.clone()),
            category: None,
            required: false,
        })
        .collect()
}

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
    let marketplace_name = plugin_id.marketplace_name().to_string();
    let plugin_name = plugin_id.plugin_name().to_string();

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
        remove_remote_plugin_cache(codex_home, marketplace_name, plugin_name)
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
    marketplace_name: String,
    plugin_name: String,
) -> Result<(), String> {
    let store = PluginStore::try_new(codex_home)
        .map_err(|err| format!("failed to resolve remote plugin cache root: {err}"))?;
    let plugin_id =
        PluginId::new(plugin_name.clone(), marketplace_name.clone()).map_err(|err| {
            format!(
                "invalid remote plugin cache id for `{plugin_name}` in `{marketplace_name}`: {err}"
            )
        })?;
    let plugin_cache_root = store.plugin_base_root(&plugin_id);
    store.uninstall(&plugin_id).map_err(|err| {
        format!(
            "failed to remove remote plugin cache entry {}: {err}",
            plugin_cache_root.display()
        )
    })
}

async fn fetch_plugin_detail(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    plugin_id: &str,
    include_download_urls: bool,
) -> Result<RemotePluginDirectoryItem, RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["ps", "plugins", plugin_id])?;
    let client = &config.http_clients;
    let mut request = authenticated_request(client.get(&url), auth);
    if include_download_urls {
        request = request.query(&[("includeDownloadUrls", true)]);
    }
    let plugin: RemotePluginDirectoryItem = send_and_decode(request, &url).await?;
    if plugin.id != plugin_id {
        return Err(RemotePluginCatalogError::UnexpectedPluginId {
            expected: plugin_id.to_string(),
            actual: plugin.id,
        });
    }
    Ok(plugin)
}
