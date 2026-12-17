use codex_client::Request;
use codex_client::RequestCompression;
use codex_client::RetryOn;
use codex_client::RetryPolicy;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
use codex_model_provider_info::REQUEST_MAX_RETRIES;
use codex_model_provider_info::STREAM_IDLE_TIMEOUT;
use http::Method;
use http::header::HeaderMap;
use std::time::Duration;
use url::Url;

/// High-level retry configuration for a provider.
///
/// This is converted into a `RetryPolicy` used by `codex-client` to drive
/// transport-level retries for unary HTTP calls.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of retries after the initial request.
    pub max_retries: u64,
    pub base_delay: Duration,
    pub retry_429: bool,
    pub retry_5xx: bool,
    pub retry_transport: bool,
}

impl RetryConfig {
    pub fn to_policy(&self) -> RetryPolicy {
        RetryPolicy {
            max_retries: self.max_retries,
            base_delay: self.base_delay,
            retry_on: RetryOn {
                retry_429: self.retry_429,
                retry_5xx: self.retry_5xx,
                retry_transport: self.retry_transport,
            },
        }
    }
}

/// Transport settings for the ChatGPT Codex deployment.
#[derive(Debug, Clone)]
pub struct Provider {
    pub(crate) base_url: Url,
    pub(crate) headers: HeaderMap,
    pub(crate) retry: RetryConfig,
    pub(crate) stream_idle_timeout: Duration,
}

impl Provider {
    pub fn chatgpt_codex(headers: HeaderMap) -> Self {
        Self {
            base_url: Url::parse(CHATGPT_CODEX_BASE_URL)
                .unwrap_or_else(|error| panic!("invalid fixed Codex URL: {error}")),
            headers,
            retry: RetryConfig {
                max_retries: REQUEST_MAX_RETRIES,
                base_delay: Duration::from_millis(200),
                retry_429: false,
                retry_5xx: true,
                retry_transport: true,
            },
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// Serves the same Codex Responses contract from the configured loopback
    /// `openai_base_url`, which configuration has already validated.
    pub fn with_base_url(mut self, base_url: Url) -> Self {
        self.base_url = base_url;
        self
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn url_for_path(&self, path: &str) -> String {
        let mut url = self.base_url.clone();
        let path = path.trim_start_matches('/');
        if !path.is_empty() {
            let joined = format!("{}/{path}", url.path().trim_end_matches('/'));
            // Treat a resource path as a path, not as an alternate URL or query.
            url.set_path(&joined);
        }
        url.into()
    }

    pub fn build_request(&self, method: Method, path: &str) -> Request {
        Request {
            method,
            url: self.url_for_path(path),
            headers: self.headers.clone(),
            body: None,
            compression: RequestCompression::None,
            timeout: None,
            max_response_bytes: None,
        }
    }

    pub fn websocket_url_for_path(&self, path: &str) -> Result<Url, url::ParseError> {
        let mut url = Url::parse(&self.url_for_path(path))?;
        // A plain-HTTP loopback endpoint speaks plain WebSocket; every other base uses TLS.
        let scheme = if url.scheme() == "http" { "ws" } else { "wss" };
        let _ = url.set_scheme(scheme);
        Ok(url)
    }
}

