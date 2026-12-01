//! Reusable HTTP client and request-builder wrappers.

use bytes::Bytes;
use futures::TryStream;
use http::Error as HttpRequestBuildError;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use opentelemetry::global;
use opentelemetry::propagation::Injector;
use reqwest::IntoUrl;
use reqwest::Method;
use serde::Serialize;
use std::cell::Cell;
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::OutboundProxyRoute;
use crate::RouteAwareRequestError;
use crate::route_aware_client_pool::RouteClientCache;
use crate::route_aware_client_pool::before_deadline;
use crate::route_aware_client_pool::check_deadline;

pub type HttpError = reqwest::Error;
pub type HttpResponse = reqwest::Response;

/// Reusable HTTP client wrapper with shared tracing and request-diagnostic behavior.
///
/// Product callers should obtain this through [`crate::HttpClientFactory`] for a fixed
/// destination or use [`crate::RouteAwareClientPool`] when request and redirect URLs can vary.
#[derive(Clone, Debug)]
pub struct HttpClient {
    inner: reqwest::Client,
    request_logging: RequestLogging,
    default_headers: Arc<HeaderMap>,
    fallback: Option<Arc<FallbackTransports>>,
}

impl HttpClient {
    pub fn new(inner: reqwest::Client) -> Self {
        Self::from_parts(inner, RequestLogging::Enabled)
    }

    /// Creates a client that suppresses request URL and response-header diagnostics.
    ///
    /// Use this for endpoints whose URLs or headers may contain credentials that are redacted by
    /// the caller above the HTTP transport boundary.
    pub fn new_without_request_logging(inner: reqwest::Client) -> Self {
        Self::from_parts(inner, RequestLogging::Disabled)
    }

    pub(crate) fn from_parts(inner: reqwest::Client, request_logging: RequestLogging) -> Self {
        Self {
            inner,
            request_logging,
            default_headers: Arc::default(),
            fallback: None,
        }
    }

    pub(crate) fn with_default_headers(mut self, headers: HeaderMap) -> Self {
        self.default_headers = Arc::new(headers);
        self
    }

    pub(crate) fn with_fallbacks(
        mut self,
        primary_route: &OutboundProxyRoute,
        routes: &[OutboundProxyRoute],
        cache: RouteClientCache,
        timeout: Option<Duration>,
    ) -> Self {
        self.fallback = Some(Arc::new(FallbackTransports {
            primary_proxy_authority: proxy_credential_authority(primary_route),
            routes: routes.to_vec(),
            cache,
            timeout,
        }));
        self
    }

    pub fn get<U>(&self, url: U) -> RequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::GET, url)
    }

    pub fn head<U>(&self, url: U) -> RequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::HEAD, url)
    }

    pub fn post<U>(&self, url: U) -> RequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::POST, url)
    }

    pub fn delete<U>(&self, url: U) -> RequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::DELETE, url)
    }

    pub fn request<U>(&self, method: Method, url: U) -> RequestBuilder
    where
        U: IntoUrl,
    {
        let diagnostic_url = self
            .request_logging_enabled()
            .then(|| diagnostic_url(url.as_str()));
        RequestBuilder::new(
            self.inner.request(method.clone(), url),
            method,
            diagnostic_url,
            self.request_logging,
            Arc::clone(&self.default_headers),
            self.fallback.clone(),
        )
    }

    pub(crate) async fn execute_without_request_logging(
        &self,
        mut request: reqwest::Request,
        deadline: Option<Instant>,
    ) -> Result<HttpResponse, RouteAwareRequestError> {
        request.headers_mut().extend(trace_headers());
        execute_with_fallbacks(&self.inner, request, self.fallback.as_deref(), deadline, true).await
    }

    pub(crate) fn log_response(&self, method: &Method, url: &str, response: &reqwest::Response) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = %response.status(),
                headers = ?diagnostic_response_headers(response.headers()),
                version = ?response.version(),
                "Request completed"
            );
        }
    }

    pub(crate) fn log_error(&self, method: &Method, url: &str, error: &reqwest::Error) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = error.status().map(|status| status.as_u16()),
                error = %diagnostic_error(error),
                "Request failed"
            );
        }
    }
    pub(crate) fn log_error_summary(&self, method: &Method, url: &str, error: &reqwest::Error) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = error.status().map(|status| status.as_u16()),
                is_timeout = error.is_timeout(),
                is_connect = error.is_connect(),
                "Request failed"
            );
        }
    }

    pub(crate) const fn request_logging_enabled(&self) -> bool {
        matches!(self.request_logging, RequestLogging::Enabled)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RequestLogging {
    #[default]
    Enabled,
    Disabled,
}

#[must_use = "requests are not sent unless `send` is awaited"]
pub struct RequestBuilder {
    builder: reqwest::RequestBuilder,
    method: Method,
    diagnostic_url: Option<String>,
    request_logging: RequestLogging,
    default_headers: Arc<HeaderMap>,
    fallback: Option<Arc<FallbackTransports>>,
}

impl std::fmt::Debug for RequestBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestBuilder")
            .field("method", &self.method)
            .field("url", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl RequestBuilder {
    fn new(
        builder: reqwest::RequestBuilder,
        method: Method,
        diagnostic_url: Option<String>,
        request_logging: RequestLogging,
        default_headers: Arc<HeaderMap>,
        fallback: Option<Arc<FallbackTransports>>,
    ) -> Self {
        Self {
            builder,
            method,
            diagnostic_url,
            request_logging,
            default_headers,
            fallback,
        }
    }

    fn map(self, f: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> Self {
        Self {
            builder: f(self.builder),
            method: self.method,
            diagnostic_url: self.diagnostic_url,
            request_logging: self.request_logging,
            default_headers: self.default_headers,
            fallback: self.fallback,
        }
    }

    pub fn headers(self, headers: HeaderMap) -> Self {
        self.map(|builder| builder.headers(headers))
    }

    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<HttpRequestBuildError>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<HttpRequestBuildError>,
    {
        self.map(|builder| builder.header(key, value))
    }

    pub fn bearer_auth<T>(self, token: T) -> Self
    where
        T: Display,
    {
        self.map(|builder| builder.bearer_auth(token))
    }

    pub fn timeout(self, timeout: Duration) -> Self {
        self.map(|builder| builder.timeout(timeout))
    }

    pub fn json<T>(self, value: &T) -> Self
    where
        T: ?Sized + Serialize,
    {
        self.map(|builder| builder.json(value))
    }

    pub fn query<T>(self, query: &T) -> Self
    where
        T: ?Sized + Serialize,
    {
        self.map(|builder| builder.query(query))
    }

    pub fn body<B>(self, body: B) -> Self
    where
        B: Into<reqwest::Body>,
    {
        self.map(|builder| builder.body(body))
    }

    /// Sets a streaming request body without exposing the underlying HTTP implementation.
    pub fn body_stream<S>(self, stream: S) -> Self
    where
        S: TryStream + Send + 'static,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        Bytes: From<S::Ok>,
    {
        self.map(|builder| builder.body(reqwest::Body::wrap_stream(stream)))
    }

    pub async fn send(self) -> Result<HttpResponse, HttpError> {
        match self.send_inner(None, false).await {
            Ok(response) => Ok(response),
            Err(RouteAwareRequestError::Request(error)) => Err(error),
            // Direct RequestBuilder callers do not use dispatch admission.
            // This path only produces request errors, including deadline errors.
            Err(error) => unreachable!("non-request error without admission: {error}"),
        }
    }

    pub(crate) async fn send_admitted(
        self,
        deadline: Option<Instant>,
    ) -> Result<HttpResponse, RouteAwareRequestError> {
        self.send_inner(deadline, true).await
    }

    async fn send_inner(
        self,
        deadline: Option<Instant>,
        admit: bool,
    ) -> Result<HttpResponse, RouteAwareRequestError> {
        let headers = trace_headers();
        let (client, request) = self.builder.headers(headers).build_split();
        let result = match request {
            Ok(mut request) => {
                apply_default_headers(request.headers_mut(), &self.default_headers);
                let result = execute_with_fallbacks(
                    &client, request, self.fallback.as_deref(), deadline, admit,
                ).await;
                if result.is_ok() {
                    crate::transport::record_headers_received();
                }
                result
            }
            Err(error) => Err(error.into()),
        };
        match result {
            Ok(response) => {
                if let (RequestLogging::Enabled, Some(url)) =
                    (self.request_logging, self.diagnostic_url.as_deref())
                {
                    tracing::debug!(
                        method = %self.method,
                        url = %url,
                        status = %response.status(),
                        headers = ?diagnostic_response_headers(response.headers()),
                        version = ?response.version(),
                        "Request completed"
                    );
                }

                Ok(response)
            }
            Err(error) => {
                if let (RequestLogging::Enabled, Some(url)) =
                    (self.request_logging, self.diagnostic_url.as_deref())
                {
                    if let RouteAwareRequestError::Request(error) = &error {
                        let status = error.status();
                        tracing::debug!(
                            method = %self.method,
                            url = %url,
                            status = status.map(|s| s.as_u16()),
                            error = %diagnostic_error(error),
                            "Request failed"
                        );
                    }
                }
                Err(error)
            }
        }
    }
}

struct FallbackTransports {
    primary_proxy_authority: Option<ProxyCredentialAuthority>,
    routes: Vec<OutboundProxyRoute>,
    cache: RouteClientCache,
    timeout: Option<Duration>,
}

// Include the proxy transport scheme so an HTTPS-to-HTTP downgrade never
// inherits credentials merely because its host/port happens to match.
type ProxyCredentialAuthority = (String, String, u16);

fn proxy_credential_authority(route: &crate::OutboundProxyRoute) -> Option<ProxyCredentialAuthority> {
    let crate::OutboundProxyRoute::Proxy { url, no_proxy: None } = route else { return None };
    let url = reqwest::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") { return None; }
    Some((url.scheme().to_string(), url.host_str()?.to_ascii_lowercase(), url.port_or_known_default()?))
}

impl std::fmt::Debug for FallbackTransports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackTransports").field("fallback_count", &self.routes.len()).finish()
    }
}

tokio::task_local! {
    // Reqwest evaluates its redirect policy while polling the execute future.
    // A scoped marker isolates concurrent requests without a client-global flag.
    static FALLBACK_REDIRECT_SEEN: Cell<bool>;
}

pub(crate) fn record_fallback_redirect() {
    let _ = FALLBACK_REDIRECT_SEEN.try_with(|seen| seen.set(true));
}

async fn execute_with_fallbacks(
    primary: &reqwest::Client,
    mut request: reqwest::Request,
    fallback: Option<&FallbackTransports>,
    deadline: Option<Instant>,
    admit: bool,
) -> Result<HttpResponse, RouteAwareRequestError> {
    let deadline = if let Some(fallback) = fallback {
        let relative = request.timeout().copied().or(fallback.timeout)
            .and_then(|timeout| Instant::now().checked_add(timeout));
        relative.into_iter().chain(deadline).min()
    } else {
        deadline
    };
    let Some(fallback) = fallback else {
        return execute_attempt(primary, request, deadline, admit).await;
    };

    let mut client = primary.clone();
    // Bind only original supplied values to the original proxy. A candidate's
    // own credentials must never become provenance for a later attempt.
    let credential_authority = fallback.primary_proxy_authority.as_ref();
    let caller_proxy_authorization = request.headers()
        .get_all(http::header::PROXY_AUTHORIZATION)
        .iter().cloned().collect::<Vec<_>>();
    let mut routes = fallback.routes.iter();
    loop {
        let replay = request.try_clone();
        let (result, redirected) = FALLBACK_REDIRECT_SEEN.scope(Cell::new(false), async {
            let result = execute_attempt(&client, request, deadline, admit).await;
            (result, FALLBACK_REDIRECT_SEEN.with(Cell::get))
        }).await;
        let error = match result {
            Err(RouteAwareRequestError::Request(error)) if error.is_connect()
                && !crate::is_permanent_connection_error(&error)
                && !redirected => error,
            other => return other,
        };
        let Some(mut replay) = replay else { return Err(error.into()) };
        let (next, route) = loop {
            let Some(route) = routes.next() else { return Err(error.into()) };
            if !crate::client_builder::is_concrete_fallback_route(route) {
                continue;
            }
            match fallback.cache.select(route, deadline).await {
                Ok(next) => break (next, route),
                Err(RouteAwareRequestError::Timeout) => {
                    return Err(request_deadline_error(admit, replay.url()));
                }
                Err(build_error) => {
                    // An unusable later route must not hide the actual network
                    // failure or veto another valid candidate.
                    tracing::debug!(
                        event.name = "codex.http.proxy_fallback_candidate_unavailable",
                        category = build_error.safe_category(),
                    );
                }
            }
        };
        replay.headers_mut().remove(http::header::PROXY_AUTHORIZATION);
        if credential_authority.zip(proxy_credential_authority(route).as_ref())
            .is_some_and(|(original, next)| original == next)
        {
            for value in &caller_proxy_authorization {
                replay.headers_mut().append(http::header::PROXY_AUTHORIZATION, value.clone());
            }
        }
        request = replay;
        client = next.inner;
    }
}

async fn execute_attempt(
    client: &reqwest::Client,
    mut request: reqwest::Request,
    deadline: Option<Instant>,
    admit: bool,
) -> Result<HttpResponse, RouteAwareRequestError> {
    let timeout_url = (deadline.is_some() && !admit).then(|| request.url().clone());
    let operation = async {
        check_deadline(deadline).map_err(|_| request_deadline_error(admit, request.url()))?;
        if let Some(deadline) = deadline {
            request.set_deadline(deadline);
        }
        crate::transport::record_send_started();
        crate::dispatch::observe_network_poll(async { client.execute(request).await })
            .await
            .map_err(RouteAwareRequestError::Request)
    };
    let send = async {
        if admit {
            crate::admit_dispatch(operation)
                .await
                .map_err(RouteAwareRequestError::Build)?
        } else {
            operation.await
        }
    };
    match before_deadline(deadline, send).await {
        Ok(result) => result,
        Err(error) => Err(timeout_url.map_or(error, |url| request_deadline_error(false, &url))),
    }
}

fn request_deadline_error(admit: bool, url: &reqwest::Url) -> RouteAwareRequestError {
    if admit {
        RouteAwareRequestError::Timeout
    } else {
        reqwest::Error::request_timeout().with_url(url.clone()).into()
    }
}

// Query parameters are provider-defined, so no value is presumed non-secret.
// Only diagnostics use this projection; transport retains the complete URL.
fn diagnostic_url(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return "<invalid URL>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn diagnostic_error(error: &reqwest::Error) -> String {
    let message = error.to_string();
    match error.url() {
        Some(url) => message.replace(url.as_str(), &diagnostic_url(url.as_str())),
        None => message,
    }
}

fn diagnostic_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut redacted = HeaderMap::new();
    for (name, value) in headers {
        if matches!(
            name.as_str(),
            "content-type" | "content-length" | "x-request-id" | "request-id"
        ) && value.as_bytes().len() <= 256
        {
            redacted.append(name, value.clone());
        }
    }
    redacted
}

pub(crate) fn apply_default_headers(headers: &mut HeaderMap, defaults: &HeaderMap) {
    for name in defaults.keys() {
        if !headers.contains_key(name) {
            for value in defaults.get_all(name) {
                headers.append(name, value.clone());
            }
        }
    }
}

struct HeaderMapInjector<'a>(&'a mut HeaderMap);

impl<'a> Injector for HeaderMapInjector<'a> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, val);
        }
    }
}

pub(crate) fn trace_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    global::get_text_map_propagator(|prop| {
        prop.inject_context(
            &Span::current().context(),
            &mut HeaderMapInjector(&mut headers),
        );
    });
    headers
}

