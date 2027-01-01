//! Owns downloading a bundle from an allowed address within a size limit.

use std::sync::Arc;
use std::sync::OnceLock;

use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareClientPool;
use url::Url;

use super::RemotePluginBundleInstallError;

const REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;

pub(super) const INVALID_URL: &str = "[invalid URL]";

// Never retain URL userinfo, path, query or fragment in diagnostics.
pub(crate) fn safe_bundle_url(url: &str) -> String {
    match Url::parse(url) {
        Ok(url) => match url.host() {
            Some(host) => format!("{}://{}", url.scheme(), host),
            None => format!("{}:", url.scheme()),
        },
        Err(_) => INVALID_URL.to_string(),
    }
}

pub(crate) fn is_allowed_bundle_download_url(url: &Url) -> bool {
    url.scheme() == "https"
}

pub(super) async fn download_remote_plugin_bundle(
    bundle_download_url: &str,
    http_clients: &RouteAwareClientPool,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    // Apply the bundle URL policy to every redirect hop before it is routed or sent, so a signed
    // target never reaches a peer the initial and final URL checks would refuse.
    let refused_redirect = Arc::new(OnceLock::new());
    let refused_redirect_slot = Arc::clone(&refused_redirect);
    let request = http_clients
        .get(bundle_download_url)
        .timeout(crate::remote::DOWNLOAD_TOTAL_TIMEOUT)
        .redirect_filter(move |url| {
            let allowed = is_allowed_bundle_download_url(url);
            if !allowed {
                let _ = refused_redirect_slot.set(safe_bundle_url(url.as_str()));
            }
            allowed
        })
        .send();
    let response = crate::remote::before_download_stall(request)
        .await
        .ok_or_else(|| RemotePluginBundleInstallError::DownloadRequest {
            url: safe_bundle_url(bundle_download_url),
            category: "stalled",
        })?
        .map_err(|source| match refused_redirect.get() {
            Some(final_url) => RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl {
                url: safe_bundle_url(bundle_download_url),
                final_url: final_url.clone(),
            },
            None => RemotePluginBundleInstallError::DownloadRequest {
                url: safe_bundle_url(bundle_download_url),
                category: source.safe_category(),
            },
        })?;

    let final_url = response.url().clone();
    // The route-aware pool follows redirects one hop at a time, re-resolving the route before each
    // request. Reject unsupported final schemes before caching the response body.
    if !is_allowed_bundle_download_url(&final_url) {
        return Err(
            RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl {
                url: safe_bundle_url(bundle_download_url),
                final_url: safe_bundle_url(final_url.as_str()),
            },
        );
    }

    let url = safe_bundle_url(final_url.as_str());
    let status = response.status();
    if !status.is_success() {
        // An error body is never displayed: it may echo the signed URL or its credentials.
        return Err(RemotePluginBundleInstallError::DownloadStatus {
            url,
            status,
            body: "[response body omitted]".to_string(),
        });
    }

    read_response_body(response, &url).await
}

async fn read_response_body(
    mut response: HttpResponse,
    url: &str,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    if let Some(content_length) = response.content_length() {
        enforce_download_size_limit(url, content_length)?;
    }

    let mut body = Vec::new();
    let unreadable = || RemotePluginBundleInstallError::DownloadBody { url: url.to_string() };
    while let Some(chunk) = crate::remote::before_download_stall(response.chunk())
        .await
        .ok_or_else(unreadable)?
        .map_err(|_| unreadable())?
    {
        let next_len = body.len() as u64 + chunk.len() as u64;
        enforce_download_size_limit(url, next_len)?;
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

fn enforce_download_size_limit(url: &str, bytes: u64) -> Result<(), RemotePluginBundleInstallError> {
    if bytes > REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES {
        return Err(RemotePluginBundleInstallError::DownloadTooLarge {
            url: url.to_string(),
            max_bytes: REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES,
        });
    }
    Ok(())
}
