use codex_http_client::Request;
use codex_model_provider_info::CHATGPT_CODEX_BASE_URL;
use codex_model_provider_info::STREAM_IDLE_TIMEOUT;
use http::Method;
use http::header::HeaderMap;
use std::time::Duration;
use url::Url;

/// Transport settings for the ChatGPT Codex deployment.
#[derive(Debug, Clone)]
pub struct Provider {
    pub(crate) base_url: Url,
    pub(crate) headers: HeaderMap,
    pub(crate) stream_idle_timeout: Duration,
}

impl Provider {
    pub fn chatgpt_codex(headers: HeaderMap) -> Self {
        Self {
            base_url: Url::parse(CHATGPT_CODEX_BASE_URL)
                .unwrap_or_else(|error| panic!("invalid fixed Codex URL: {error}")),
            headers,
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
            headers: self.headers.clone(),
            ..Request::new(method, self.url_for_path(path))
        }
    }

    pub fn responses_websocket_url(&self) -> Result<Url, url::ParseError> {
        let mut url = Url::parse(&self.url_for_path("responses"))?;
        // A plain-HTTP loopback endpoint speaks plain WebSocket; every other base uses TLS.
        let scheme = if url.scheme() == "http" { "ws" } else { "wss" };
        let _ = url.set_scheme(scheme);
        Ok(url)
    }
}

