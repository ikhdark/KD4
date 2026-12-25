//! Owns uploading a plugin archive to the share service.

use std::path::Path;
use std::time::Duration;

use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_login::CodexAuth;
use codex_login::default_client::default_headers;
use http::Method;
use http::StatusCode;
use serde::Deserialize;
use serde::Serialize;

use crate::plugin_bundle_archive::PluginBundlePackError;
use crate::plugin_bundle_archive::pack_plugin_bundle_tar_gz;
use super::access::RemotePluginShareDiscoverability;
use super::access::RemotePluginShareTarget;
use super::super::*;

const REMOTE_PLUGIN_SHARE_MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;

const UPLOAD_ACK_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

const UPLOAD_ACK_DRAIN_MAX_BYTES: usize = 8 * 1024;

const UPLOAD_ACK_DRAIN_MAX_CHUNKS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemoteWorkspacePluginUploadUrlRequest<'a> {
    filename: &'a str,
    mime_type: &'a str,
    size_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemoteWorkspacePluginUploadUrlResponse {
    pub(super) file_id: String,
    pub(super) upload_url: String,
    pub(super) etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct RemoteWorkspacePluginCreateRequest {
    pub(super) file_id: String,
    pub(super) etag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) discoverability: Option<RemotePluginShareDiscoverability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) share_targets: Option<Vec<RemotePluginShareTarget>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RemoteWorkspacePluginCreateResponse {
    pub(super) plugin_id: String,
    pub(super) share_url: Option<String>,
}

pub(super) async fn create_workspace_plugin_upload(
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

pub(super) async fn put_workspace_plugin_upload(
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

pub(super) async fn finalize_workspace_plugin_upload(
    client: &RouteAwareClientPool,
    auth: &CodexAuth,
    url: &str,
    body: RemoteWorkspacePluginCreateRequest,
) -> Result<RemoteWorkspacePluginCreateResponse, RemotePluginCatalogError> {
    let request = authenticated_request(client.post(url), auth).json(&body);
    send_and_decode(request, url).await
}

pub(super) fn archive_filename(plugin_path: &Path) -> Result<String, RemotePluginCatalogError> {
    let plugin_name = plugin_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RemotePluginCatalogError::InvalidPluginPath {
            path: plugin_path.to_path_buf(),
            reason: "plugin path must end in a valid UTF-8 directory name".to_string(),
        })?;
    Ok(format!("{plugin_name}.tar.gz"))
}

pub(super) fn archive_plugin_for_upload(plugin_path: &Path) -> Result<Vec<u8>, RemotePluginCatalogError> {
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

pub(super) async fn send_and_expect_status(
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
