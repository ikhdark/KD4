use crate::types::AccountsCheckResponse;
use crate::types::CodeTaskDetailsResponse;
use crate::types::CodexUserSettingsResponse;
use crate::types::CodexWorkspaceMessagesResponse;
use crate::types::ConfigBundleResponse;
use crate::types::PaginatedListTaskListItem;
use crate::types::RateLimitReachedKind as BackendRateLimitReachedKind;
use crate::types::RateLimitStatusPayload;
use crate::types::TokenUsageProfile;
use crate::types::TurnAttemptsSiblingTurnsResponse;
use anyhow::Result;
use codex_api::SharedAuthProvider;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use codex_login::CodexAuth;
use codex_login::default_client::get_codex_user_agent;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::protocol::CreditsSnapshot;
use codex_protocol::protocol::RateLimitReachedType;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::SpendControlLimitSnapshot;
use http::Method;
use http::StatusCode;
use http::header::CACHE_CONTROL;
use http::header::CONTENT_TYPE;
use http::header::HeaderMap;
use http::header::HeaderName;
use http::header::HeaderValue;
use http::header::USER_AGENT;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;

pub(crate) mod analytics;
mod chatgpt_turn_cost;
pub(crate) mod plan_history;
pub(crate) mod profile;
mod rate_limit_resets;
pub(crate) mod task_usage;
mod thread_usage;
pub(crate) mod turn_usage;

pub use chatgpt_turn_cost::ChatgptThreadTurnCosts;
pub use chatgpt_turn_cost::ChatgptTurnCost;
pub use thread_usage::ThreadUsage;
pub use thread_usage::ThreadUsageBreakdownGroup;

pub enum RequestError {
    LocalAuth(anyhow::Error),
    InvalidResponse(anyhow::Error),
    /// Headers arrived, but the response did not complete. The request may have taken effect.
    IncompleteResponse {
        method: String,
        status: StatusCode,
        source: codex_http_client::HttpError,
    },
    UnexpectedStatus {
        method: String,
        /// Diagnostic URL with userinfo, query and fragment removed for client-produced errors.
        url: String,
        status: StatusCode,
        content_type: String,
        /// Bounded response body for callers that explicitly inspect it. Do not log it.
        body: String,
        retry_after: Option<codex_http_client::RetryAfter>,
    },
    Other(anyhow::Error),
}

impl RequestError {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::UnexpectedStatus { status, .. } | Self::IncompleteResponse { status, .. } => {
                Some(*status)
            }
            Self::Other(_) | Self::LocalAuth(_) | Self::InvalidResponse(_) => None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(StatusCode::UNAUTHORIZED)
    }

    pub fn retry_after(&self) -> Option<codex_http_client::RetryAfter> {
        match self {
            Self::UnexpectedStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

impl fmt::Debug for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalAuth(err) => f.debug_tuple("LocalAuth").field(err).finish(),
            Self::InvalidResponse(err) => f.debug_tuple("InvalidResponse").field(err).finish(),
            Self::Other(err) => f.debug_tuple("Other").field(err).finish(),
            Self::IncompleteResponse {
                method,
                status,
                source,
            } => f
                .debug_struct("IncompleteResponse")
                .field("method", method)
                .field("status", status)
                .field("source", source)
                .finish(),
            Self::UnexpectedStatus {
                method,
                url,
                status,
                content_type,
                body,
                retry_after,
            } => f
                .debug_struct("UnexpectedStatus")
                .field("method", method)
                .field("url", &diagnostic_url(url))
                .field("status", status)
                .field("content_type", content_type)
                .field("body_bytes", &body.len())
                .field("retry_after", retry_after)
                .finish(),
        }
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteResponse { method, status, .. } => write!(
                f,
                "{method} request dispatched; response incomplete after HTTP {status}"
            ),
            Self::UnexpectedStatus {
                method,
                url,
                status,
                content_type,
                body,
                ..
            } => write!(
                f,
                "{method} {} failed: {status}; content-type={content_type}; diagnostic_body_bytes={}",
                diagnostic_url(url),
                body.len()
            ),
            Self::Other(err) | Self::LocalAuth(err) | Self::InvalidResponse(err) => {
                write!(f, "{err}")
            }
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::IncompleteResponse { source, .. } => Some(source),
            Self::UnexpectedStatus { .. } => None,
            Self::Other(err) | Self::LocalAuth(err) | Self::InvalidResponse(err) => {
                Some(err.as_ref())
            }
        }
    }
}

impl From<anyhow::Error> for RequestError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AddCreditsNudgeCreditType {
    Credits,
    UsageLimit,
}

/// A task POST can have succeeded without returning a usable task ID.
#[derive(Debug)]
pub enum CreateTaskError {
    Request(RequestError),
    /// Reconcile with the backend before attempting another creation.
    OutcomeUnknown(anyhow::Error),
}

impl fmt::Display for CreateTaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => write!(f, "{error}"),
            Self::OutcomeUnknown(error) => write!(
                f,
                "Task creation outcome unknown; check for an existing task before retrying: {error}"
            ),
        }
    }
}

impl std::error::Error for CreateTaskError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Request(error) => Some(error),
            Self::OutcomeUnknown(error) => Some(error.as_ref()),
        }
    }
}

#[derive(Serialize)]
struct SendAddCreditsNudgeEmailRequest {
    credit_type: AddCreditsNudgeCreditType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathStyle {
    /// /api/codex/…
    CodexApi,
    /// /wham/…
    ChatGptApi,
}

impl PathStyle {
    pub fn from_base_url(base_url: &str) -> Self {
        url::Url::parse(base_url)
            .as_ref()
            .map_or(PathStyle::CodexApi, Self::from_url)
    }

    fn from_url(url: &url::Url) -> Self {
        if has_backend_api_path(url) {
            Self::ChatGptApi
        } else {
            Self::CodexApi
        }
    }

    fn segments(self) -> &'static [&'static str] {
        match self {
            Self::CodexApi => &["api", "codex"],
            Self::ChatGptApi => &["wham"],
        }
    }
}

fn has_backend_api_path(url: &url::Url) -> bool {
    url.path_segments()
        .is_some_and(|mut segments| segments.any(|segment| segment == "backend-api"))
}

/// Retain only the HTTP(S) origin and path. Never format the input on a parse failure.
fn diagnostic_url(input: &str) -> String {
    match url::Url::parse(input) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            format!("{}{}", url.origin().ascii_serialization(), url.path())
        }
        _ => "<invalid HTTP URL>".to_owned(),
    }
}

fn backend_request_base(base_url: &str) -> std::result::Result<url::Url, &'static str> {
    let mut url =
        url::Url::parse(base_url.trim_end_matches('/')).map_err(|_| "Invalid backend base URL")?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Backend base URL must have an HTTP(S) origin");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Backend base URL must not contain a query or fragment");
    }
    if url.scheme() == "https"
        && matches!(url.host_str(), Some("chatgpt.com" | "chat.openai.com"))
        && url.username().is_empty()
        && url.password().is_none()
        && !has_backend_api_path(&url)
    {
        let path = format!("{}/backend-api", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    Ok(url)
}

/// Resolve an existing backend-relative route against the shared base URL.
pub fn backend_request_url(base_url: &str, path: &str) -> Result<String> {
    let base_url = backend_request_base(base_url).map_err(|message| anyhow::anyhow!(message))?;
    // The existing route can contain pre-encoded segments and a query.
    Ok(format!(
        "{}/{}",
        base_url.as_str().trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
}

/// Build the task details URL with the same routing and ID validation as Client.
pub fn task_details_url(base_url: &str, task_id: &str) -> Result<String> {
    let base_url = backend_request_base(base_url).map_err(|message| anyhow::anyhow!(message))?;
    let style = PathStyle::from_url(&base_url);
    task_url(&base_url, style, task_id, None).map(Into::into)
}

fn backend_route_url<'route>(
    base_url: &url::Url,
    style: PathStyle,
    route: impl IntoIterator<Item = &'route str>,
) -> Result<url::Url> {
    let mut url = base_url.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Invalid backend base URL"))?
        .pop_if_empty()
        .extend(style.segments().iter().copied())
        .extend(route);
    Ok(url)
}

fn valid_task_id(task_id: &str) -> bool {
    !matches!(task_id, "" | "." | "..")
}

fn task_url(
    base_url: &url::Url,
    style: PathStyle,
    task_id: &str,
    sibling_turn_id: Option<&str>,
) -> Result<url::Url> {
    anyhow::ensure!(
        valid_task_id(task_id),
        "Task ID must not be empty or a URL dot segment"
    );
    if let Some(turn_id) = sibling_turn_id {
        anyhow::ensure!(
            !matches!(turn_id, "" | "." | ".."),
            "Turn ID must not be empty or a URL dot segment"
        );
        backend_route_url(
            base_url,
            style,
            ["tasks", task_id, "turns", turn_id, "sibling_turns"],
        )
    } else {
        backend_route_url(base_url, style, ["tasks", task_id])
    }
}

#[derive(Clone)]
pub struct Client {
    base_url: std::result::Result<url::Url, &'static str>,
    http: RouteAwareClientPool,
    auth_provider: SharedAuthProvider,
    user_agent: Option<HeaderValue>,
    chatgpt_account_id: Option<String>,
    chatgpt_account_is_fedramp: bool,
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
            .field("chatgpt_account_id", &self.chatgpt_account_id)
            .field(
                "chatgpt_account_is_fedramp",
                &self.chatgpt_account_is_fedramp,
            )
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

    /// Creates a client that never forwards its credentials to a redirect destination.
    pub fn new_without_redirects(
        base_url: impl Into<String>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        let http =
            RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_redirects_or_request_logging(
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
            chatgpt_account_id: None,
            chatgpt_account_is_fedramp: false,
            path_style,
            request_timeout: None,
        }
    }

    pub fn from_auth(
        base_url: impl Into<String>,
        auth: &CodexAuth,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self::new(base_url, http_client_factory)
            .with_user_agent(get_codex_user_agent())
            .with_auth_provider(codex_model_provider::auth_provider_from_auth(auth))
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

    pub fn with_chatgpt_account_id(mut self, account_id: impl Into<String>) -> Self {
        self.chatgpt_account_id = Some(account_id.into());
        self
    }

    pub fn with_fedramp_routing_header(mut self) -> Self {
        self.chatgpt_account_is_fedramp = true;
        self
    }

    pub fn with_path_style(mut self, style: PathStyle) -> Self {
        self.path_style = style;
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
        if let Some(acc) = &self.chatgpt_account_id {
            let value = HeaderValue::from_str(acc)
                .map_err(|err| RequestError::LocalAuth(anyhow::Error::new(err)))?;
            h.insert(HeaderName::from_static("chatgpt-account-id"), value);
        }
        if self.chatgpt_account_is_fedramp
            && let Ok(name) = HeaderName::from_bytes(b"X-OpenAI-Fedramp")
        {
            h.insert(name, HeaderValue::from_static("true"));
        }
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
            let retry_after = codex_http_client::RetryAfter::from_headers(res.headers());
            let body = codex_http_client::collect_error_body(res.bytes_stream())
                .await
                .unwrap_or_else(|| "[HTTP error body unavailable]".to_string());
            return Err(RequestError::UnexpectedStatus {
                method: method.to_string(),
                url: diagnostic_url(url),
                status,
                content_type,
                body,
                retry_after,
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

    pub async fn get_rate_limits(&self) -> Result<RateLimitSnapshot> {
        let snapshots = self.get_rate_limits_many().await?;
        let preferred = snapshots
            .iter()
            .find(|snapshot| snapshot.limit_id.as_deref() == Some("codex"))
            .cloned();
        Ok(preferred.unwrap_or_else(|| snapshots[0].clone()))
    }

    pub async fn get_rate_limits_many(&self) -> Result<Vec<RateLimitSnapshot>> {
        Ok(self.get_rate_limits_with_reset_credits().await?.rate_limits)
    }

    pub async fn get_accounts_check(
        &self,
    ) -> std::result::Result<AccountsCheckResponse, RequestError> {
        let url = self.route_url("accounts/check")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, _) = self.exec_request_detailed(req, "GET", url).await?;
        serde_json::from_str(&body)
            .map_err(|_| RequestError::Other(anyhow::anyhow!("Invalid accounts response.")))
    }

    pub async fn get_token_usage_profile(&self) -> Result<TokenUsageProfile> {
        let url = self.route_url("profiles/me")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    pub async fn send_add_credits_nudge_email(
        &self,
        credit_type: AddCreditsNudgeCreditType,
    ) -> std::result::Result<(), RequestError> {
        let url = self.route_url("accounts/send_add_credits_nudge_email")?;
        let url = url.as_str();
        let req = self
            .request(Method::POST, url)
            .headers(self.headers()?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&SendAddCreditsNudgeEmailRequest { credit_type });
        self.exec_request_detailed(req, "POST", url).await?;
        Ok(())
    }

    pub async fn list_tasks(
        &self,
        limit: Option<i32>,
        task_filter: Option<&str>,
        environment_id: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<PaginatedListTaskListItem> {
        let url = self.list_tasks_url(limit, task_filter, environment_id, cursor)?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json::<PaginatedListTaskListItem>(url, &ct, &body)
    }

    pub async fn list_cloud_environments(
        &self,
        repo: Option<(&str, &str)>,
    ) -> Result<Vec<crate::CloudEnvironment>> {
        let mut url = self.route_url("environments")?;
        if let Some((owner, repo)) = repo {
            url.path_segments_mut().map_err(|_| anyhow::anyhow!("invalid environment base URL"))?
                .extend(["by-repo", "github", owner, repo]);
        }
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    fn list_tasks_url(
        &self,
        limit: Option<i32>,
        task_filter: Option<&str>,
        environment_id: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<url::Url> {
        let mut url = self.route_url("tasks/list")?;
        if limit.is_none() && task_filter.is_none() && environment_id.is_none() && cursor.is_none()
        {
            return Ok(url);
        }
        {
            let mut query = url.query_pairs_mut();
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(task_filter) = task_filter {
                query.append_pair("task_filter", task_filter);
            }
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
            if let Some(environment_id) = environment_id {
                query.append_pair("environment_id", environment_id);
            }
        }
        Ok(url)
    }

    pub async fn get_task_details(&self, task_id: &str) -> Result<CodeTaskDetailsResponse> {
        let (parsed, _body, _ct) = self.get_task_details_with_body(task_id).await?;
        Ok(parsed)
    }

    pub async fn get_task_details_with_body(
        &self,
        task_id: &str,
    ) -> Result<(CodeTaskDetailsResponse, String, String)> {
        let url = task_url(self.base_url()?, self.path_style, task_id, None)?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        let parsed: CodeTaskDetailsResponse = self.decode_json(url, &ct, &body)?;
        parsed.validate_task_id(task_id)?;
        Ok((parsed, body, ct))
    }

    pub async fn list_sibling_turns(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<TurnAttemptsSiblingTurnsResponse> {
        let url = task_url(self.base_url()?, self.path_style, task_id, Some(turn_id))?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json::<TurnAttemptsSiblingTurnsResponse>(url, &ct, &body)
    }

    /// Fetch the selected cloud-managed config bundle from codex-backend.
    ///
    /// `GET /api/codex/config/bundle` (Codex API style) or
    /// `GET /wham/config/bundle` (ChatGPT backend-api style).
    pub async fn get_config_bundle(
        &self,
    ) -> std::result::Result<ConfigBundleResponse, RequestError> {
        let url = self.route_url("config/bundle")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json::<ConfigBundleResponse>(url, &ct, &body)
            .map_err(RequestError::InvalidResponse)
    }

    /// Fetch authenticated Codex user settings from the active backend route.
    ///
    /// Uses `GET /api/codex/settings/user` for Codex API hosts and
    /// `GET /wham/settings/user` for ChatGPT `backend-api` hosts.
    pub async fn get_user_settings(
        &self,
    ) -> std::result::Result<CodexUserSettingsResponse, RequestError> {
        let url = self.route_url("settings/user")?;
        let url = url.as_str();
        let req = self
            .request(Method::GET, url)
            .headers(self.headers()?)
            .header(
                CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store"),
            );
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json::<CodexUserSettingsResponse>(url, &ct, &body)
            .map_err(RequestError::from)
    }

    pub async fn list_workspace_messages(
        &self,
    ) -> std::result::Result<CodexWorkspaceMessagesResponse, RequestError> {
        let url = self.route_url("workspace-messages")?;
        let url = url.as_str();
        let req = self
            .request(Method::GET, url)
            .headers(self.headers()?)
            .header(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json::<CodexWorkspaceMessagesResponse>(url, &ct, &body)
            .map_err(RequestError::from)
    }

    /// Create a new task (user turn) by POSTing to the appropriate backend path
    /// based on `path_style`. Returns the created task id.
    pub async fn create_task(
        &self,
        request_body: serde_json::Value,
    ) -> std::result::Result<String, CreateTaskError> {
        let url = self
            .route_url("tasks")
            .map_err(|error| CreateTaskError::Request(error.into()))?;
        let url = url.as_str();
        let req = self
            .request(Method::POST, url)
            .headers(self.headers().map_err(CreateTaskError::Request)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&request_body);
        let (body, ct) = self.exec_request_detailed(req, "POST", url).await.map_err(|error| {
            // A send error used here can occur after transmission. Neither a
            // lost response nor a gateway error establishes that creation failed.
            if matches!(error, RequestError::Other(_) | RequestError::IncompleteResponse { .. })
                || error.status().is_some_and(|status| {
                    status.is_server_error() || status.is_redirection()
                        || status == StatusCode::REQUEST_TIMEOUT
                })
            {
                CreateTaskError::OutcomeUnknown(error.into())
            } else {
                CreateTaskError::Request(error)
            }
        })?;
        let value = self.decode_json::<serde_json::Value>(url, &ct, &body)
            .map_err(CreateTaskError::OutcomeUnknown)?;
        let id = value.get("task")
            .and_then(|task| task.get("id"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("id").and_then(serde_json::Value::as_str));
        match id {
            Some(id) if valid_task_id(id) && !id.trim().is_empty() => Ok(id.to_owned()),
            Some(_) => Err(CreateTaskError::OutcomeUnknown(anyhow::anyhow!(
                "POST returned an unusable task ID"
            ))),
            None => Err(CreateTaskError::OutcomeUnknown(anyhow::anyhow!(
                "POST succeeded but no task id found; content-type={ct}; body_bytes={}",
                body.len()
            ))),
        }
    }

    // rate limit helpers
    fn rate_limit_snapshots_from_payload(
        payload: RateLimitStatusPayload,
    ) -> Vec<RateLimitSnapshot> {
        let plan_type = Some(Self::map_plan_type(payload.plan_type));
        let rate_limit_reached_type = payload
            .rate_limit_reached_type
            .flatten()
            .and_then(|details| Self::map_rate_limit_reached_type(details.kind));
        let mut snapshots = vec![Self::make_rate_limit_snapshot(
            Some("codex".to_string()),
            /*limit_name*/ None,
            payload.rate_limit.flatten().map(|details| *details),
            payload.credits.flatten().map(|details| *details),
            payload.spend_control.flatten().map(|details| *details),
            plan_type,
            rate_limit_reached_type,
        )];
        if let Some(additional) = payload.additional_rate_limits.flatten() {
            snapshots.extend(
                additional
                    .into_iter()
                    .map(|details| Self::make_additional_rate_limit_snapshot(details, plan_type)),
            );
        }
        snapshots
    }

    fn make_additional_rate_limit_snapshot(
        details: codex_backend_openapi_models::models::AdditionalRateLimitDetails,
        plan_type: Option<AccountPlanType>,
    ) -> RateLimitSnapshot {
        Self::make_rate_limit_snapshot(
            Some(details.metered_feature),
            Some(details.limit_name),
            details.rate_limit.flatten().map(|rate_limit| *rate_limit),
            /*credits*/ None,
            /*spend_control*/ None,
            plan_type,
            /*rate_limit_reached_type*/ None,
        )
    }

    fn make_rate_limit_snapshot(
        limit_id: Option<String>,
        limit_name: Option<String>,
        rate_limit: Option<crate::types::RateLimitStatusDetails>,
        credits: Option<crate::types::CreditStatusDetails>,
        spend_control: Option<codex_backend_openapi_models::models::SpendControlStatusDetails>,
        plan_type: Option<AccountPlanType>,
        rate_limit_reached_type: Option<RateLimitReachedType>,
    ) -> RateLimitSnapshot {
        let (primary, secondary) = match rate_limit {
            Some(details) => (
                Self::map_rate_limit_window(details.primary_window),
                Self::map_rate_limit_window(details.secondary_window),
            ),
            None => (None, None),
        };
        let spend_control_reached = spend_control.as_ref().map(|details| details.reached);
        let individual_limit = spend_control
            .and_then(|details| details.individual_limit.flatten())
            .map(|details| Self::map_individual_limit(*details));
        RateLimitSnapshot {
            limit_id,
            limit_name,
            primary,
            secondary,
            credits: Self::map_credits(credits),
            individual_limit,
            spend_control_reached,
            plan_type,
            rate_limit_reached_type,
        }
    }

    fn map_rate_limit_reached_type(
        kind: BackendRateLimitReachedKind,
    ) -> Option<RateLimitReachedType> {
        match kind {
            BackendRateLimitReachedKind::RateLimitReached => {
                Some(RateLimitReachedType::RateLimitReached)
            }
            BackendRateLimitReachedKind::WorkspaceOwnerCreditsDepleted => {
                Some(RateLimitReachedType::WorkspaceOwnerCreditsDepleted)
            }
            BackendRateLimitReachedKind::WorkspaceMemberCreditsDepleted => {
                Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted)
            }
            BackendRateLimitReachedKind::WorkspaceOwnerUsageLimitReached => {
                Some(RateLimitReachedType::WorkspaceOwnerUsageLimitReached)
            }
            BackendRateLimitReachedKind::WorkspaceMemberUsageLimitReached => {
                Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached)
            }
            BackendRateLimitReachedKind::Unknown => None,
        }
    }

    fn map_rate_limit_window(
        window: Option<Option<Box<crate::types::RateLimitWindowSnapshot>>>,
    ) -> Option<RateLimitWindow> {
        let snapshot = window.flatten().map(|details| *details)?;

        let used_percent = f64::from(snapshot.used_percent);
        let window_minutes = Self::window_minutes_from_seconds(snapshot.limit_window_seconds);
        let resets_at = Some(snapshot.reset_at);
        Some(RateLimitWindow {
            used_percent,
            window_minutes,
            resets_at,
        })
    }

    fn map_credits(credits: Option<crate::types::CreditStatusDetails>) -> Option<CreditsSnapshot> {
        let details = credits?;

        Some(CreditsSnapshot {
            has_credits: details.has_credits,
            unlimited: details.unlimited,
            balance: details.balance.flatten(),
        })
    }

    fn map_individual_limit(
        details: crate::types::SpendControlLimitDetails,
    ) -> SpendControlLimitSnapshot {
        SpendControlLimitSnapshot {
            limit: details.limit,
            used: details.used,
            remaining_percent: details.remaining_percent,
            resets_at: details.reset_at,
        }
    }

    fn map_plan_type(plan_type: crate::types::PlanType) -> AccountPlanType {
        match plan_type {
            crate::types::PlanType::Free => AccountPlanType::Free,
            crate::types::PlanType::Go => AccountPlanType::Go,
            crate::types::PlanType::Plus => AccountPlanType::Plus,
            crate::types::PlanType::Pro => AccountPlanType::Pro,
            crate::types::PlanType::ProMax => AccountPlanType::ProMax,
            crate::types::PlanType::ProLite => AccountPlanType::ProLite,
            crate::types::PlanType::Team => AccountPlanType::Team,
            crate::types::PlanType::SelfServeBusinessProLite => {
                AccountPlanType::SelfServeBusinessProLite
            }
            crate::types::PlanType::SelfServeBusinessUsageBased => {
                AccountPlanType::SelfServeBusinessUsageBased
            }
            crate::types::PlanType::Business => AccountPlanType::Business,
            crate::types::PlanType::Ent26 => AccountPlanType::Ent26,
            crate::types::PlanType::EnterpriseCbpAutomation => {
                AccountPlanType::EnterpriseCbpAutomation
            }
            crate::types::PlanType::EnterpriseCbpUsageBased => {
                AccountPlanType::EnterpriseCbpUsageBased
            }
            crate::types::PlanType::Enterprise => AccountPlanType::Enterprise,
            crate::types::PlanType::Edu | crate::types::PlanType::Education => AccountPlanType::Edu,
            // The fork's account protocol does not yet expose these upstream tiers.
            crate::types::PlanType::EduPlus | crate::types::PlanType::EduPro => {
                AccountPlanType::Unknown
            }
            crate::types::PlanType::Guest
            | crate::types::PlanType::FreeWorkspace
            | crate::types::PlanType::Quorum
            | crate::types::PlanType::K12
            | crate::types::PlanType::Unknown => AccountPlanType::Unknown,
        }
    }

    fn window_minutes_from_seconds(seconds: i32) -> Option<i64> {
        if seconds <= 0 {
            return None;
        }

        let seconds_i64 = i64::from(seconds);
        Some((seconds_i64 + 59) / 60)
    }
}


