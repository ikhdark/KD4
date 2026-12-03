use super::*;
use crate::plugin_bundle_archive::PluginBundlePackError;
use crate::plugin_bundle_archive::pack_plugin_bundle_tar_gz;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_login::CodexAuth;
use codex_login::default_client::default_headers;
use codex_utils_absolute_path::AbsolutePathBuf;
use http::Method;
use http::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::Duration;
use tracing::warn;

mod checkout;
mod local_paths;

const REMOTE_PLUGIN_SHARE_MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;
// Keep the common immediate mapping visibility without making remote
// mutations wait indefinitely on best-effort local cache persistence.
const LOCAL_PATH_UPDATE_WAIT: Duration = Duration::from_millis(100);
const UPLOAD_ACK_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
const UPLOAD_ACK_DRAIN_MAX_BYTES: usize = 8 * 1024;
const UPLOAD_ACK_DRAIN_MAX_CHUNKS: usize = 8;

pub use checkout::checkout_remote_plugin_share;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginShareSaveResult {
    pub remote_plugin_id: String,
    pub share_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemotePluginShareAccessPolicy {
    pub discoverability: Option<RemotePluginShareDiscoverability>,
    pub share_targets: Option<Vec<RemotePluginShareTarget>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemotePluginShareDiscoverability {
    Listed,
    Unlisted,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemotePluginShareUpdateDiscoverability {
    Unlisted,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePluginSharePrincipalType {
    User,
    Group,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePluginShareTarget {
    pub principal_type: RemotePluginSharePrincipalType,
    pub principal_id: String,
    pub role: RemotePluginShareTargetRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemotePluginSharePrincipal {
    pub principal_type: RemotePluginSharePrincipalType,
    pub principal_id: String,
    pub role: RemotePluginSharePrincipalRole,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePluginShareTargetRole {
    Reader,
    Editor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePluginSharePrincipalRole {
    Reader,
    Editor,
    Owner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginShareUpdateTargetsResult {
    pub principals: Vec<RemotePluginSharePrincipal>,
    pub discoverability: RemotePluginShareDiscoverability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemoteWorkspacePluginUploadUrlRequest<'a> {
    filename: &'a str,
    mime_type: &'a str,
    size_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RemoteWorkspacePluginUploadUrlResponse {
    file_id: String,
    upload_url: String,
    etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemoteWorkspacePluginCreateRequest {
    file_id: String,
    etag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    discoverability: Option<RemotePluginShareDiscoverability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    share_targets: Option<Vec<RemotePluginShareTarget>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RemoteWorkspacePluginCreateResponse {
    plugin_id: String,
    share_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemotePluginShareUpdateTargetsRequest {
    discoverability: RemotePluginShareUpdateDiscoverability,
    targets: Vec<RemotePluginShareTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RemotePluginShareUpdateTargetsResponse {
    principals: Vec<RemotePluginSharePrincipal>,
    discoverability: RemotePluginShareDiscoverability,
}

pub async fn save_remote_plugin_share(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
    plugin_path: &AbsolutePathBuf,
    remote_plugin_id: Option<&str>,
    access_policy: RemotePluginShareAccessPolicy,
) -> Result<RemotePluginShareSaveResult, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    save_remote_plugin_share_with_client(
        client,
        config,
        auth,
        codex_home,
        plugin_path,
        remote_plugin_id,
        access_policy,
    )
    .await
}

async fn save_remote_plugin_share_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    codex_home: &Path,
    plugin_path: &AbsolutePathBuf,
    remote_plugin_id: Option<&str>,
    access_policy: RemotePluginShareAccessPolicy,
) -> Result<RemotePluginShareSaveResult, RemotePluginCatalogError> {
    let home = codex_home.to_path_buf();
    let path = plugin_path.clone();
    let owner = remote_plugin_id.map(str::to_owned);
    let mapping_check = tokio::task::spawn_blocking(move || {
        let paths = local_paths::load_plugin_share_local_paths(&home)?;
        local_paths::check_share_path_owner(&paths, &path, owner.as_deref())
    }).await;
    // Save/delete retain best-effort local metadata, except when an existing
    // association proves a different share already owns this path.
    if let Ok(Err(error)) = mapping_check
        && error.kind() == io::ErrorKind::AlreadyExists
    {
        return Err(RemotePluginCatalogError::UnexpectedResponse(error.to_string()));
    }
    let finalize_url = if let Some(remote_plugin_id) = remote_plugin_id {
        remote_plugin_service_url(
            config,
            &["public", "plugins", "workspace", remote_plugin_id],
        )?
    } else {
        remote_plugin_service_url(config, &["public", "plugins", "workspace"])?
    };
    let share_targets = access_policy.share_targets;
    let share_targets =
        ensure_unlisted_workspace_target(auth, access_policy.discoverability, share_targets)?;
    let plugin_path_for_archive = plugin_path.as_path().to_path_buf();
    let (filename, archive_bytes) = tokio::task::spawn_blocking(move || {
        let filename = archive_filename(&plugin_path_for_archive)?;
        let archive_bytes = archive_plugin_for_upload(&plugin_path_for_archive)?;
        Ok::<_, RemotePluginCatalogError>((filename, archive_bytes))
    })
    .await
    .map_err(RemotePluginCatalogError::ArchiveJoin)??;
    let upload = create_workspace_plugin_upload(
        client,
        config,
        auth,
        &filename,
        archive_bytes.len(),
        remote_plugin_id,
    )
    .await?;
    let etag = upload
        .etag
        .ok_or(RemotePluginCatalogError::MissingUploadEtag)?;
    put_workspace_plugin_upload(client, &upload.upload_url, archive_bytes).await?;
    let response = finalize_workspace_plugin_upload(
        client,
        auth,
        &finalize_url,
        RemoteWorkspacePluginCreateRequest {
            file_id: upload.file_id,
            etag,
            discoverability: access_policy.discoverability,
            share_targets,
        },
    )
    .await?;
    if response.plugin_id.is_empty() {
        return Err(RemotePluginCatalogError::UnexpectedResponse(
            "workspace plugin create response did not include a plugin id".to_string(),
        ));
    }

    let mapping_update = local_paths::enqueue_plugin_share_local_path_update(
        codex_home,
        response.plugin_id.clone(),
        Some(plugin_path.clone()),
    );
    if let Ok(Ok(Err(error))) = tokio::time::timeout(LOCAL_PATH_UPDATE_WAIT, mapping_update).await
        && error.kind() == io::ErrorKind::AlreadyExists
    {
        warn!(remote_plugin_id = response.plugin_id, "remote share saved without an ambiguous local association: {error}");
    }

    Ok(RemotePluginShareSaveResult {
        remote_plugin_id: response.plugin_id,
        share_url: response.share_url,
    })
}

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
            warn!("ignoring unavailable plugin share local path mapping: {error}");
            BTreeMap::new()
        }
        Err(error) => {
            warn!("plugin share local path mapping read did not complete: {error}");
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

pub fn load_plugin_share_remote_ids_by_local_path(
    codex_home: &Path,
) -> io::Result<BTreeMap<AbsolutePathBuf, String>> {
    let local_paths = local_paths::load_plugin_share_local_paths(codex_home)?;
    let mut remote_ids = BTreeMap::new();
    let mut ambiguous = std::collections::BTreeSet::new();
    for (remote_plugin_id, local_plugin_path) in local_paths {
        if !is_valid_remote_plugin_id(&remote_plugin_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid remote plugin id in share local path mapping: {remote_plugin_id}"),
            ));
        }
        if ambiguous.contains(&local_plugin_path) {
            continue;
        }
        if remote_ids.insert(local_plugin_path.clone(), remote_plugin_id).is_some() {
            remote_ids.remove(&local_plugin_path);
            warn!(path = %local_plugin_path.display(), "ignoring ambiguous local plugin share association");
            ambiguous.insert(local_plugin_path);
        }
    }
    Ok(remote_ids)
}

pub async fn delete_remote_plugin_share(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
    remote_plugin_id: &str,
) -> Result<(), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let url = remote_plugin_service_url(
        config,
        &["public", "plugins", "workspace", remote_plugin_id],
    )?;
    let client = &config.http_clients;
    let request = authenticated_request(client.delete(&url), auth);
    send_and_expect_status(request, Some(&url), &[StatusCode::NO_CONTENT]).await?;
    let mapping_update = local_paths::enqueue_plugin_share_local_path_update(
        codex_home,
        remote_plugin_id.to_string(),
        /*local_plugin_path*/ None,
    );
    let _ = tokio::time::timeout(LOCAL_PATH_UPDATE_WAIT, mapping_update).await;
    Ok(())
}

pub async fn update_remote_plugin_share_targets(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    remote_plugin_id: &str,
    targets: Vec<RemotePluginShareTarget>,
    discoverability: RemotePluginShareUpdateDiscoverability,
) -> Result<RemotePluginShareUpdateTargetsResult, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let target_discoverability = match discoverability {
        RemotePluginShareUpdateDiscoverability::Unlisted => {
            RemotePluginShareDiscoverability::Unlisted
        }
        RemotePluginShareUpdateDiscoverability::Private => {
            RemotePluginShareDiscoverability::Private
        }
    };
    let targets =
        ensure_unlisted_workspace_target(auth, Some(target_discoverability), Some(targets))?
            .unwrap_or_default();
    let url = remote_plugin_service_url(config, &["ps", "plugins", remote_plugin_id, "shares"])?;
    let client = &config.http_clients;
    let request = authenticated_request(client.request(Method::PUT, &url), auth).json(
        &RemotePluginShareUpdateTargetsRequest {
            discoverability,
            targets,
        },
    );
    let response: RemotePluginShareUpdateTargetsResponse = send_and_decode(request, &url).await?;
    Ok(RemotePluginShareUpdateTargetsResult {
        principals: response.principals,
        discoverability: response.discoverability,
    })
}

fn ensure_unlisted_workspace_target(
    auth: &CodexAuth,
    discoverability: Option<RemotePluginShareDiscoverability>,
    targets: Option<Vec<RemotePluginShareTarget>>,
) -> Result<Option<Vec<RemotePluginShareTarget>>, RemotePluginCatalogError> {
    if discoverability != Some(RemotePluginShareDiscoverability::Unlisted) {
        return Ok(targets);
    }
    let account_id = auth.get_account_id().ok_or_else(|| {
        RemotePluginCatalogError::UnexpectedResponse(
            "workspace plugin share requires an account id".to_string(),
        )
    })?;
    let mut targets = targets.unwrap_or_default();
    if !targets.iter().any(|target| {
        target.principal_type == RemotePluginSharePrincipalType::Workspace
            && target.principal_id == account_id
    }) {
        targets.push(RemotePluginShareTarget {
            principal_type: RemotePluginSharePrincipalType::Workspace,
            principal_id: account_id,
            role: RemotePluginShareTargetRole::Reader,
        });
    }
    Ok(Some(targets))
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
        let Some(next_page_token) = response.pagination.next_page_token else {
            return Ok(plugins);
        };
        if !seen_page_tokens.insert(next_page_token.clone()) {
            return Err(RemotePluginCatalogError::UnexpectedResponse(
                "remote plugin catalog returned a repeated pagination token".to_string(),
            ));
        }
        page_token = Some(next_page_token);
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

async fn create_workspace_plugin_upload(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    filename: &str,
    size_bytes: usize,
    remote_plugin_id: Option<&str>,
) -> Result<RemoteWorkspacePluginUploadUrlResponse, RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["public", "plugins", "workspace", "upload-url"])?;
    let request = authenticated_request(client.post(&url), auth).json(
        &RemoteWorkspacePluginUploadUrlRequest {
            filename,
            mime_type: "application/gzip",
            size_bytes,
            plugin_id: remote_plugin_id,
        },
    );
    send_and_decode(request, &url).await
}

async fn put_workspace_plugin_upload(
    client: &RouteAwareClientPool,
    upload_url: &str,
    archive_bytes: Vec<u8>,
) -> Result<(), RemotePluginCatalogError> {
    let request = client
        .request(Method::PUT, upload_url)
        .redirect_filter(|_| false)
        .headers(default_headers())
        .timeout(REMOTE_PLUGIN_CATALOG_TIMEOUT)
        .header("x-ms-blob-type", "BlockBlob")
        .header("Content-Type", "application/gzip")
        .body(archive_bytes);
    send_and_expect_status(
        request,
        None,
        &[StatusCode::OK, StatusCode::CREATED],
    ).await
}

async fn finalize_workspace_plugin_upload(
    client: &RouteAwareClientPool,
    auth: &CodexAuth,
    url: &str,
    body: RemoteWorkspacePluginCreateRequest,
) -> Result<RemoteWorkspacePluginCreateResponse, RemotePluginCatalogError> {
    let request = authenticated_request(client.post(url), auth).json(&body);
    send_and_decode(request, url).await
}

fn archive_filename(plugin_path: &Path) -> Result<String, RemotePluginCatalogError> {
    let plugin_name = plugin_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RemotePluginCatalogError::InvalidPluginPath {
            path: plugin_path.to_path_buf(),
            reason: "plugin path must end in a valid UTF-8 directory name".to_string(),
        })?;
    Ok(format!("{plugin_name}.tar.gz"))
}

fn archive_plugin_for_upload(plugin_path: &Path) -> Result<Vec<u8>, RemotePluginCatalogError> {
    pack_plugin_bundle_tar_gz(plugin_path, REMOTE_PLUGIN_SHARE_MAX_ARCHIVE_BYTES).map_err(|err| match err {
        PluginBundlePackError::InvalidPluginPath { path, reason } => {
            RemotePluginCatalogError::InvalidPluginPath { path, reason }
        }
        PluginBundlePackError::ArchiveTooLarge { bytes, max_bytes } => {
            RemotePluginCatalogError::ArchiveTooLarge { bytes, max_bytes }
        }
        PluginBundlePackError::Io { source } => RemotePluginCatalogError::Archive {
            path: plugin_path.to_path_buf(),
            source,
        },
    })
}

async fn send_and_expect_status(
    request: RouteAwareRequestBuilder,
    // None denotes a signed workspace upload, never an API diagnostic URL.
    api_url: Option<&str>,
    expected_statuses: &[StatusCode],
) -> Result<(), RemotePluginCatalogError> {
    let mut response = request
        .send()
        .await
        .map_err(|source| match api_url {
            Some(url) => RemotePluginCatalogError::Request { url: url.to_owned(), source },
            None => RemotePluginCatalogError::SignedUploadRequest { category: source.safe_category() },
        })?;
    let status = response.status();
    if !expected_statuses.contains(&status) {
        let body = if api_url.is_some() {
            codex_http_client::collect_error_body(response.bytes_stream()).await.unwrap_or_default()
        } else {
            "response body omitted".to_owned()
        };
        return Err(RemotePluginCatalogError::UnexpectedStatus {
            url: api_url.unwrap_or("workspace plugin upload URL").to_owned(),
            status,
            body,
        });
    }
    if api_url.is_none() {
        // The signed upload acknowledgement is unused. Reuse connections for
        // small acknowledgements without letting a slow body delay finalization.
        let _ = tokio::time::timeout(UPLOAD_ACK_DRAIN_TIMEOUT, async {
            let mut bytes = 0usize;
            for _ in 0..UPLOAD_ACK_DRAIN_MAX_CHUNKS {
                let Ok(Some(chunk)) = response.chunk().await else {
                    break;
                };
                bytes = bytes.saturating_add(chunk.len());
                if bytes >= UPLOAD_ACK_DRAIN_MAX_BYTES {
                    break;
                }
            }
        })
        .await;
    } else {
        while let Ok(Some(_)) = response.chunk().await {}
    }
    Ok(())
}
