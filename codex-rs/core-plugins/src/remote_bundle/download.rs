//! Owns downloading a bundle from an allowed address within a size limit.

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareClientPool;
use url::Host;
use url::Url;

use super::RemotePluginBundleInstallError;

const REMOTE_PLUGIN_BUNDLE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) const REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;

#[cfg(debug_assertions)]
const TEST_ALLOW_LOOPBACK_HTTP_REMOTE_PLUGIN_BUNDLES_ENV: &str =
    "CODEX_TEST_ALLOW_HTTP_REMOTE_PLUGIN_BUNDLE_DOWNLOADS";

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

pub(crate) fn allow_test_loopback_http_bundle_downloads() -> bool {
    #[cfg(debug_assertions)]
    {
        if let Ok(value) = std::env::var(TEST_ALLOW_LOOPBACK_HTTP_REMOTE_PLUGIN_BUNDLES_ENV) {
            return value == "1";
        }
    }

    false
}

pub(crate) fn is_allowed_bundle_download_url(url: &Url, allow_loopback_http: bool) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => allow_loopback_http && is_loopback_url(url),
        _ => false,
    }
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => addr.is_loopback(),
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

pub(super) async fn download_remote_plugin_bundle_with_limit(
    bundle_download_url: &str,
    max_bytes: u64,
    http_clients: &RouteAwareClientPool,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    // Apply the bundle URL policy to every redirect hop before it is routed or sent, so a signed
    // target never reaches a peer the initial and final URL checks would refuse.
    let allow_loopback_http = allow_test_loopback_http_bundle_downloads();
    let refused_redirect = Arc::new(OnceLock::new());
    let refused_redirect_slot = Arc::clone(&refused_redirect);
    let response = http_clients
        .get(bundle_download_url)
        .timeout(REMOTE_PLUGIN_BUNDLE_DOWNLOAD_TIMEOUT)
        .redirect_filter(move |url| {
            let allowed = is_allowed_bundle_download_url(url, allow_loopback_http);
            if !allowed {
                let _ = refused_redirect_slot.set(safe_bundle_url(url.as_str()));
            }
            allowed
        })
        .send()
        .await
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
    if !is_allowed_bundle_download_url(&final_url, allow_test_loopback_http_bundle_downloads()) {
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

    read_response_body_with_limit(response, &url, max_bytes).await
}

async fn read_response_body_with_limit(
    mut response: HttpResponse,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    if let Some(content_length) = response.content_length() {
        enforce_download_size_limit(url, content_length, max_bytes)?;
    }

    let mut body = Vec::new();
    while let Some(chunk) =
        response
            .chunk()
            .await
            .map_err(|_| RemotePluginBundleInstallError::DownloadBody {
                url: url.to_string(),
            })?
    {
        let next_len = body.len() as u64 + chunk.len() as u64;
        enforce_download_size_limit(url, next_len, max_bytes)?;
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

fn enforce_download_size_limit(
    url: &str,
    bytes: u64,
    max_bytes: u64,
) -> Result<(), RemotePluginBundleInstallError> {
    if bytes > max_bytes {
        return Err(RemotePluginBundleInstallError::DownloadTooLarge {
            url: url.to_string(),
            max_bytes,
        });
    }
    Ok(())
}
