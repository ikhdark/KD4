//! Sending an authenticated backend request.

use anyhow::Result;
use codex_api::SharedAuthProvider;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_login::CodexAuth;
use codex_login::default_client::get_codex_user_agent;
use http::Method;
use http::header::CONTENT_TYPE;
use http::header::HeaderMap;
use http::header::HeaderValue;
use http::header::USER_AGENT;
use serde::de::DeserializeOwned;
use std::fmt;

mod accounts;
mod chatgpt_turn_cost;
mod cloud_tasks;
pub(crate) mod plan_history;
pub(crate) mod profile;
mod rate_limit_resets;
mod rate_limits;
mod request_error;
mod routes;
mod settings;
mod signed_in_read;
pub(crate) mod task_usage;
mod thread_usage;
pub(crate) mod usage_capture;
mod workspace_messages;

pub use accounts::AccountEntry;
pub use accounts::AccountsCheckResponse;
pub use accounts::AddCreditsNudgeCreditType;
pub use cloud_tasks::task_details_url;
pub use signed_in_read::get_json_with_recovery;
pub use thread_usage::ThreadUsage;
pub use thread_usage::ThreadUsageBreakdownGroup;
pub use workspace_messages::CodexWorkspaceMessage;
pub use workspace_messages::CodexWorkspaceMessageType;
pub use workspace_messages::CodexWorkspaceMessagesResponse;
pub use request_error::RequestError;
pub use routes::backend_request_url;
use request_error::diagnostic_url;
use routes::PathStyle;
use routes::backend_request_base;
use routes::backend_route_url;

#[derive(Clone)]
pub struct Client {
    base_url: std::result::Result<url::Url, &'static str>,
    http: RouteAwareClientPool,
    auth_provider: SharedAuthProvider,
    user_agent: Option<HeaderValue>,
    path_style: PathStyle,
    request_timeout: Option<std::time::Duration>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field(
                "base_url",
                &self
                    .base_url
                    .as_ref()
                    .map(|url| diagnostic_url(url.as_str())),
            )
            .field("auth_provider", &"<provider>")
            .field("user_agent", &self.user_agent)
            .field("path_style", &self.path_style)
            .finish_non_exhaustive()
    }
}

impl Client {
    pub fn new(base_url: impl Into<String>, http_client_factory: HttpClientFactory) -> Self {
        let http = RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_request_logging(
            http_client_factory,
            ClientRouteClass::Api,
        );
        Self::with_http(base_url.into(), http)
    }

    /// Keeps explicit usage diagnostics on the configured route, with no redirects,
    /// transport replays, or header logging, even with a cloneable JSON body.
    pub fn new_for_usage_diagnostics(
        base_url: impl Into<String>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        let http = RouteAwareClientPool::with_builder(
            http_client_factory,
            ClientRouteClass::Api,
            codex_http_client::HttpClientBuilder::new()
                .with_chatgpt_cloudflare_cookie_store()
                .without_redirects()
                .without_protocol_retries()
                .without_request_logging(),
        );
        Self::with_http(base_url.into(), http)
    }

    fn with_http(base_url: String, http: RouteAwareClientPool) -> Self {
        // Constructors remain infallible; no base-derived route can dispatch with an error.
        let base_url = backend_request_base(&base_url);
        let path_style = base_url
            .as_ref()
            .map_or(PathStyle::CodexApi, PathStyle::from_url);
        Self {
            base_url,
            http,
            auth_provider: codex_model_provider::unauthenticated_auth_provider(),
            user_agent: None,
            path_style,
            request_timeout: None,
        }
    }

    pub fn with_auth_provider(mut self, auth: SharedAuthProvider) -> Self {
        self.auth_provider = auth;
        self
    }

    /// Refreshes credentials without discarding the caller's shared transport pool.
    pub fn with_auth(self, auth: &CodexAuth) -> Self {
        self.with_user_agent(get_codex_user_agent())
            .with_auth_provider(codex_model_provider::auth_provider_from_auth(auth))
    }

    pub fn with_user_agent(mut self, ua: impl Into<String>) -> Self {
        if let Ok(hv) = HeaderValue::from_str(&ua.into()) {
            self.user_agent = Some(hv);
        }
        self
    }

    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    fn headers(&self) -> std::result::Result<HeaderMap, RequestError> {
        let mut h = HeaderMap::new();
        if let Some(ua) = &self.user_agent {
            h.insert(USER_AGENT, ua.clone());
        } else {
            h.insert(USER_AGENT, HeaderValue::from_static("codex-cli"));
        }
        self.auth_provider
            .try_add_auth_headers(&mut h)
            .map_err(|err| RequestError::LocalAuth(anyhow::Error::new(err)))?;
        Ok(h)
    }

    fn base_url(&self) -> Result<&url::Url> {
        self.base_url
            .as_ref()
            .map_err(|&message| anyhow::anyhow!(message))
    }

    fn route_url(&self, route: &str) -> Result<url::Url> {
        backend_route_url(self.base_url()?, self.path_style, route.split('/'))
    }

    fn request(&self, method: Method, url: &str) -> RouteAwareRequestBuilder {
        let request = self.http.request(method, url);
        match self.request_timeout {
            Some(timeout) => request.timeout(timeout),
            None => request,
        }
    }

    async fn exec_request(
        &self,
        req: RouteAwareRequestBuilder,
        method: &str,
        url: &str,
    ) -> Result<(String, String)> {
        self.exec_request_detailed(req, method, url)
            .await
            .map_err(Into::into)
    }

    async fn exec_request_detailed(
        &self,
        req: RouteAwareRequestBuilder,
        method: &str,
        url: &str,
    ) -> std::result::Result<(String, String), RequestError> {
        let res = codex_http_client::with_dispatch_guard(
            self.auth_provider.dispatch_guard(),
            req.send(),
        )
        .await
        .map_err(|source| anyhow::Error::new(source.without_url()))?;
        let status = res.status();
        let content_type = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !status.is_success() {
            let headers = res.headers().clone();
            let retry_after = codex_http_client::RetryAfter::from_headers(&headers);
            let body = codex_http_client::collect_error_body(res.bytes_stream())
                .await
                .unwrap_or_else(|| "[HTTP error body unavailable]".to_string());
            let credential_rejected =
                codex_api::is_http_authentication_failure(status, Some(&headers), Some(&body));
            return Err(RequestError::UnexpectedStatus {
                method: method.to_string(),
                url: diagnostic_url(url),
                status,
                content_type,
                body,
                retry_after,
                credential_rejected,
            });
        }
        let body = res
            .text()
            .await
            .map_err(|source| RequestError::IncompleteResponse {
                method: method.to_string(),
                status,
                source: source.without_url(),
            })?;
        Ok((body, content_type))
    }

    fn decode_json<T: DeserializeOwned>(&self, url: &str, ct: &str, body: &str) -> Result<T> {
        match serde_json::from_str::<T>(body) {
            Ok(v) => Ok(v),
            Err(e) => {
                // Callers log this text and return it over RPC. The untyped
                // body can hold account or managed-config data; keep its size.
                anyhow::bail!(
                    "Decode error for {}: {:?} at line {} column {}; content-type={ct}; body_bytes={}",
                    diagnostic_url(url),
                    e.classify(),
                    e.line(),
                    e.column(),
                    body.len()
                );
            }
        }
    }
}
