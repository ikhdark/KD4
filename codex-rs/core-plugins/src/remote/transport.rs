use super::CODEX_PRODUCT_SKU;
use super::MAX_REMOTE_PLUGIN_LIST_BYTES;
use super::MAX_REMOTE_PLUGIN_LIST_PAGES;
use super::OAI_PRODUCT_SKU_HEADER;
use super::REMOTE_INSTALLED_PLUGIN_INVENTORY_TIMEOUT;
use super::directory_wire::ReadableRecords;
use super::REMOTE_PLUGIN_CATALOG_TIMEOUT;
use super::REMOTE_PLUGIN_LIST_PAGE_LIMIT;
use super::REMOTE_PLUGIN_LIST_TIMEOUT;
use super::RemotePluginCatalogError;
use super::RemotePluginDirectoryItem;
use super::RemotePluginInstalledItem;
use super::RemotePluginInstalledResponse;
use super::RemotePluginListResponse;
use super::RemotePluginScope;
use super::RemotePluginServiceConfig;
use codex_http_client::RetryAfter;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_login::CodexAuth;
use codex_login::default_client::default_headers;
use std::collections::HashSet;
use std::future::Future;
use std::ops::ControlFlow;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

const MAX_REMOTE_INSTALLED_PLUGIN_INVENTORY_PAGES: usize = 100;

pub(super) async fn fetch_directory_plugins_for_scope_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
) -> Result<Vec<RemotePluginDirectoryItem>, RemotePluginCatalogError> {
    fetch_plugin_list_pages("remote plugin catalog", |page_token, remaining| async move {
        get_remote_plugin_list_page(
            client,
            config,
            auth,
            scope,
            page_token.as_deref(),
            remaining,
        )
        .await
    })
    .await
}

pub(super) async fn fetch_shared_workspace_plugins_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<Vec<RemotePluginDirectoryItem>, RemotePluginCatalogError> {
    fetch_plugin_list_pages(
        "remote shared workspace plugin listing",
        |page_token, remaining| async move {
            get_workspace_plugins_page(
                client, config, auth, "shared", page_token.as_deref(), remaining,
            )
            .await
        },
    )
    .await
}

pub(super) async fn fetch_created_workspace_plugins_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<Vec<RemotePluginDirectoryItem>, RemotePluginCatalogError> {
    fetch_plugin_list_pages(
        "remote created workspace plugin listing",
        |page_token, remaining| async move {
            get_workspace_plugins_page(
                client, config, auth, "created", page_token.as_deref(), remaining,
            )
            .await
        },
    )
    .await
}

async fn fetch_plugin_list_pages<F>(
    listing: &'static str,
    mut fetch_page: impl FnMut(Option<String>, usize) -> F,
) -> Result<Vec<RemotePluginDirectoryItem>, RemotePluginCatalogError>
where
    F: Future<Output = Result<(RemotePluginListResponse, usize), RemotePluginCatalogError>>,
{
    let deadline = tokio::time::Instant::now() + REMOTE_PLUGIN_LIST_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        let mut plugins = Vec::new();
        let mut page_token = None;
        let mut seen_page_tokens = HashSet::new();
        let mut seen_plugin_ids = HashSet::new();
        let mut remaining_bytes = MAX_REMOTE_PLUGIN_LIST_BYTES;
        for _ in 0..MAX_REMOTE_PLUGIN_LIST_PAGES {
            if tokio::time::Instant::now() >= deadline {
                return Err(RemotePluginCatalogError::ListingTimeout { listing });
            }
            if remaining_bytes == 0 {
                return Err(remote_plugin_list_budget_exceeded());
            }
            let (response, page_bytes) = fetch_page(page_token, remaining_bytes).await?;
            remaining_bytes -= page_bytes;
            // Keep the first record in endpoint order, including when later records conflict.
            plugins.extend(
                response
                    .plugins
                    .records
                    .into_iter()
                    .filter(|plugin| seen_plugin_ids.insert(plugin.id.clone())),
            );
            page_token = response.pagination.checked_next_token(&mut seen_page_tokens)?;
            if page_token.is_none() {
                return Ok(plugins);
            }
        }
        // Callers cache and merge the aggregate as complete. Never return a partial listing.
        Err(RemotePluginCatalogError::UnexpectedResponse(format!(
            "{listing} exceeded {MAX_REMOTE_PLUGIN_LIST_PAGES} pages"
        )))
    })
    .await;
    match result {
        // Inline decoding can complete on the same poll that crosses the deadline.
        Ok(result) if tokio::time::Instant::now() < deadline => result,
        _ => Err(RemotePluginCatalogError::ListingTimeout { listing }),
    }
}

pub(super) async fn fetch_installed_plugins_for_scope_with_download_url(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
) -> Result<ReadableRecords<RemotePluginInstalledItem>, RemotePluginCatalogError> {
    fetch_installed_plugins_for_scope_with_download_url_with_client(
        &config.http_clients,
        config,
        auth,
        scope,
        /*include_download_urls*/ true,
    )
    .await
}

pub(super) async fn fetch_installed_plugins_for_scope_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
) -> Result<Vec<RemotePluginInstalledItem>, RemotePluginCatalogError> {
    fetch_installed_plugins_for_scope_with_download_url_with_client(
        client, config, auth, scope, /*include_download_urls*/ false,
    )
    .await
    .map(|plugins| plugins.records)
}

async fn fetch_installed_plugins_for_scope_with_download_url_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
    include_download_urls: bool,
) -> Result<ReadableRecords<RemotePluginInstalledItem>, RemotePluginCatalogError> {
    let mut plugins = ReadableRecords { records: Vec::new(), unreadable: 0 };
    let _ = scan_installed_plugin_pages(
        client,
        config,
        auth,
        scope,
        include_download_urls,
        |page| {
            plugins.records.extend(page.records);
            plugins.unreadable += page.unreadable;
            ControlFlow::<()>::Continue(())
        },
    )
    .await?;
    Ok(plugins)
}

pub(super) async fn scan_installed_plugin_pages<T>(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
    include_download_urls: bool,
    mut visit_page: impl FnMut(ReadableRecords<RemotePluginInstalledItem>) -> ControlFlow<T>,
) -> Result<Option<T>, RemotePluginCatalogError> {
    let deadline = tokio::time::Instant::now() + REMOTE_INSTALLED_PLUGIN_INVENTORY_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        let mut page_token: Option<String> = None;
        let mut seen_page_tokens = HashSet::new();
        let mut seen_plugin_ids = HashSet::new();
        let mut remaining_bytes = MAX_REMOTE_PLUGIN_LIST_BYTES;
        for _ in 0..MAX_REMOTE_INSTALLED_PLUGIN_INVENTORY_PAGES {
            if tokio::time::Instant::now() >= deadline {
                return Err(RemotePluginCatalogError::InventoryTimeout);
            }
            if remaining_bytes == 0 {
                return Err(remote_plugin_list_budget_exceeded());
            }
            let (response, page_bytes) = get_remote_plugin_installed_page(
                client,
                config,
                auth,
                scope,
                page_token.as_deref(),
                include_download_urls,
                remaining_bytes,
            )
            .await?;
            if tokio::time::Instant::now() >= deadline {
                return Err(RemotePluginCatalogError::InventoryTimeout);
            }
            remaining_bytes -= page_bytes;
            // Match the directory pager's first-record policy across all consumers.
            let page = ReadableRecords {
                records: response.plugins.records.into_iter()
                    .filter(|plugin| seen_plugin_ids.insert(plugin.plugin.id.clone()))
                    .collect(),
                unreadable: response.plugins.unreadable,
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(RemotePluginCatalogError::InventoryTimeout);
            }
            if let ControlFlow::Break(found) = visit_page(page) {
                return Ok(Some(found));
            }
            page_token = response.pagination.checked_next_token(&mut seen_page_tokens)?;
            if page_token.is_none() {
                return Ok(None);
            }
        }
        Err(RemotePluginCatalogError::UnexpectedResponse(format!(
            "remote installed plugin inventory exceeded {MAX_REMOTE_INSTALLED_PLUGIN_INVENTORY_PAGES} pages"
        )))
    })
    .await;
    match result {
        Ok(result) if tokio::time::Instant::now() < deadline => result,
        _ => Err(RemotePluginCatalogError::InventoryTimeout),
    }
}

async fn get_remote_plugin_list_page(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
    page_token: Option<&str>,
    remaining_bytes: usize,
) -> Result<(RemotePluginListResponse, usize), RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["ps", "plugins", "list"])?;
    let request = || {
        let request = authenticated_request(client.get(&url), auth)
            .query(&[("scope", scope.api_value())])
            .query(&[("limit", REMOTE_PLUGIN_LIST_PAGE_LIMIT)]);
        match page_token {
            Some(page_token) => request.query(&[("pageToken", page_token)]),
            None => request,
        }
    };
    read_and_decode_with_limit(request, &url, remaining_bytes.min(MAX_PLUGIN_JSON_BYTES)).await
}

async fn get_workspace_plugins_page(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    listing: &str,
    page_token: Option<&str>,
    remaining_bytes: usize,
) -> Result<(RemotePluginListResponse, usize), RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["ps", "plugins", "workspace", listing])?;
    let request = || {
        let request = authenticated_request(client.get(&url), auth)
            .query(&[("limit", REMOTE_PLUGIN_LIST_PAGE_LIMIT)]);
        match page_token {
            Some(page_token) => request.query(&[("pageToken", page_token)]),
            None => request,
        }
    };
    read_and_decode_with_limit(request, &url, remaining_bytes.min(MAX_PLUGIN_JSON_BYTES)).await
}

async fn get_remote_plugin_installed_page(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemotePluginScope,
    page_token: Option<&str>,
    include_download_urls: bool,
    remaining_bytes: usize,
) -> Result<(RemotePluginInstalledResponse, usize), RemotePluginCatalogError> {
    let url = remote_plugin_service_url(config, &["ps", "plugins", "installed"])?;
    let request = || {
        let mut request = authenticated_request(client.get(&url), auth)
            .query(&[("scope", scope.api_value())]);
        if include_download_urls {
            request = request.query(&[("includeDownloadUrls", true)]);
        }
        if let Some(page_token) = page_token {
            request = request.query(&[("pageToken", page_token)]);
        }
        request
    };
    read_and_decode_with_limit(request, &url, remaining_bytes.min(MAX_PLUGIN_JSON_BYTES)).await
}

pub(super) fn remote_plugin_service_url(
    config: &RemotePluginServiceConfig,
    path_segments: &[&str],
) -> Result<String, RemotePluginCatalogError> {
    for &segment in path_segments {
        // URL path setters omit these segments, which would change the requested endpoint.
        if matches!(segment, "." | "..") {
            return Err(RemotePluginCatalogError::InvalidRequestPathSegment {
                segment: segment.to_string(),
            });
        }
    }
    let mut url =
        Url::parse(&config.chatgpt_base_url).map_err(RemotePluginCatalogError::InvalidBaseUrl)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| RemotePluginCatalogError::InvalidBaseUrlPath)?;
        segments.pop_if_empty();
        segments.extend(path_segments);
    }
    Ok(url.to_string())
}

pub(super) fn ensure_chatgpt_auth(auth: Option<&CodexAuth>) -> Result<&CodexAuth, RemotePluginCatalogError> {
    let Some(auth) = auth else {
        return Err(RemotePluginCatalogError::AuthRequired);
    };
    Ok(auth)
}

pub(super) fn authenticated_request(
    request: RouteAwareRequestBuilder,
    auth: &CodexAuth,
) -> RouteAwareRequestBuilder {
    request
        .timeout(REMOTE_PLUGIN_CATALOG_TIMEOUT)
        .headers(default_headers())
        .headers(codex_model_provider::auth_provider_from_auth(auth).to_auth_headers())
        .header(OAI_PRODUCT_SKU_HEADER, CODEX_PRODUCT_SKU)
}

/// Sends a request that may change something, once.
pub(super) async fn send_and_decode<T: serde::de::DeserializeOwned + Send + 'static>(
    request: RouteAwareRequestBuilder,
    url: &str,
) -> Result<T, RemotePluginCatalogError> {
    send_and_decode_with_limit(request, url, MAX_PLUGIN_JSON_BYTES, &mut None)
        .await
        .map(|(value, _)| value)
}

/// Sends a request that only reads, and repeats it after a transient failure.
pub(super) async fn read_and_decode<T: serde::de::DeserializeOwned + Send + 'static>(
    request: impl Fn() -> RouteAwareRequestBuilder,
    url: &str,
) -> Result<T, RemotePluginCatalogError> {
    read_and_decode_with_limit(request, url, MAX_PLUGIN_JSON_BYTES)
        .await
        .map(|(value, _)| value)
}

const MAX_READ_RETRIES: u64 = 2;
const READ_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
/// A repetition must start within this time after the first attempt. It stays
/// well inside the limits of the listings that are read page by page.
const READ_RETRY_WINDOW: Duration = Duration::from_secs(20);

async fn read_and_decode_with_limit<T: serde::de::DeserializeOwned + Send + 'static>(
    request: impl Fn() -> RouteAwareRequestBuilder,
    url: &str,
    max_bytes: usize,
) -> Result<(T, usize), RemotePluginCatalogError> {
    let cutoff = Instant::now() + READ_RETRY_WINDOW;
    let mut retries = 0;
    loop {
        let mut retry_after = None;
        let error = match send_and_decode_with_limit(request(), url, max_bytes, &mut retry_after).await {
            Ok(decoded) => return Ok(decoded),
            Err(error) => error,
        };
        retries += 1;
        let retry_at = codex_http_client::paced_retry_deadline(
            Instant::now(),
            codex_http_client::capped_backoff(READ_RETRY_BASE_DELAY, retries, READ_RETRY_WINDOW),
            retry_after.map(RetryAfter::deadline),
            None,
        );
        if retries > MAX_READ_RETRIES
            || retry_at >= cutoff
            || retry_after.is_some_and(RetryAfter::is_out_of_range)
            || !error.error_data().retryable
        {
            return Err(error);
        }
        tracing::debug!(%error, "repeating a remote plugin read after a transient failure");
        tokio::time::sleep_until(retry_at).await;
    }
}

async fn send_and_decode_with_limit<T: serde::de::DeserializeOwned + Send + 'static>(
    request: RouteAwareRequestBuilder,
    url: &str,
    max_bytes: usize,
    retry_after: &mut Option<RetryAfter>,
) -> Result<(T, usize), RemotePluginCatalogError> {
    let response = request
        .send()
        .await
        .map_err(|source| RemotePluginCatalogError::Request {
            url: url.to_string(),
            source,
        })?;
    *retry_after = RetryAfter::from_headers(response.headers());
    let body = read_plugin_http_response(response, max_bytes)
        .await
        .map_err(|error| match error {
            PluginHttpResponseError::Status { status, body } => {
                RemotePluginCatalogError::UnexpectedStatus {
                    url: url.to_string(),
                    status,
                    body,
                }
            }
            PluginHttpResponseError::Body(source) => RemotePluginCatalogError::Body {
                url: url.to_string(),
                source,
            },
            PluginHttpResponseError::Stalled => {
                RemotePluginCatalogError::ListingTimeout { listing: "remote plugin response" }
            }
            PluginHttpResponseError::TooLarge { max_bytes }
                if max_bytes < MAX_PLUGIN_JSON_BYTES =>
            {
                remote_plugin_list_budget_exceeded()
            }
            PluginHttpResponseError::TooLarge { max_bytes } => {
                RemotePluginCatalogError::UnexpectedResponse(format!(
                    "remote plugin response exceeds {max_bytes} bytes"
                ))
            }
        })?;

    let bytes = body.len();
    let value = decode_plugin_json(body).await.map_err(|source| RemotePluginCatalogError::Decode {
        url: url.to_string(),
        source,
    })?;
    Ok((value, bytes))
}

pub(crate) async fn decode_plugin_json<T: serde::de::DeserializeOwned + Send + 'static>(
    body: Vec<u8>,
) -> Result<T, serde_json::Error> {
    const INLINE_JSON_BYTES: usize = 128 * 1024;
    static DECODE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    if body.len() <= INLINE_JSON_BYTES {
        return serde_json::from_slice(&body);
    }

    let slot = DECODE_SLOTS.acquire().await.map_err(|err| {
        serde_json::Error::io(std::io::Error::other(err))
    })?;
    tokio::task::spawn_blocking(move || {
        // Keep the slot until parsing actually ends even if the caller times out.
        let _slot = slot;
        serde_json::from_slice(&body)
    })
    .await
    .map_err(|err| serde_json::Error::io(std::io::Error::other(err)))?
}

fn remote_plugin_list_budget_exceeded() -> RemotePluginCatalogError {
    RemotePluginCatalogError::ListingTooLarge
}

pub(crate) const MAX_PLUGIN_JSON_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PluginHttpResponseError {
    #[error("HTTP status {status}: {body}")]
    Status {
        status: http::StatusCode,
        body: String,
    },
    #[error("failed to read response body: {0}")]
    Body(#[source] codex_http_client::HttpError),
    #[error("the server sent nothing for {} seconds", DOWNLOAD_STALL_TIMEOUT.as_secs())]
    Stalled,
    #[error("response exceeds {max_bytes} bytes")]
    TooLarge { max_bytes: usize },
}

/// A download is limited by its size and by this time without new data. The total
/// time only ends one that trickles forever: 100 MB must arrive on a slow line too.
pub(crate) const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits for a response or for its next part. `None` if the server stalls.
pub(crate) async fn before_download_stall<T>(part: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(DOWNLOAD_STALL_TIMEOUT, part).await.ok()
}

pub(crate) async fn read_plugin_http_response(
    mut response: codex_http_client::HttpResponse,
    max_bytes: usize,
) -> Result<Vec<u8>, PluginHttpResponseError> {
    let status = response.status();
    let success = status.is_success();
    let limit = if success { max_bytes } else { 8 * 1024 };
    let mut body = Vec::new();
    let mut diagnostic = String::new();
    loop {
        let Some(chunk) = before_download_stall(response.chunk()).await else {
            return Err(PluginHttpResponseError::Stalled);
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(source) if success => return Err(PluginHttpResponseError::Body(source)),
            Err(source) => {
                diagnostic = format!("\n[failed to read response body: {source}]");
                break;
            }
        };
        let remaining = limit - body.len();
        if chunk.len() > remaining {
            if success {
                return Err(PluginHttpResponseError::TooLarge { max_bytes });
            }
            body.extend_from_slice(&chunk[..remaining]);
            diagnostic = format!("\n[response body truncated after {limit} bytes]");
            break;
        }
        body.extend_from_slice(&chunk);
    }
    if !success {
        return Err(PluginHttpResponseError::Status {
            status,
            body: format!("{}{diagnostic}", String::from_utf8_lossy(&body)),
        });
    }
    Ok(body)
}
