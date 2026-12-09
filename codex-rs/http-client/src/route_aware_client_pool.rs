use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;

use bytes::Bytes;
use futures::TryStream;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::PROXY_AUTHORIZATION;
use reqwest::IntoUrl;
use serde::Serialize;
use tokio::time::Instant;

use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClient;
use crate::HttpClientBuilder;
use crate::HttpClientFactory;
use crate::OutboundProxyPolicy;
use crate::OutboundProxyRoute;
use crate::outbound_proxy::ProxyDecisionToken;
use crate::transport::TransportPreparationPhase;
use crate::route_aware_redirect::MAX_REDIRECTS;
use crate::route_aware_redirect::PreparedRedirect;
use crate::route_aware_redirect::insert_referer;
use crate::route_aware_redirect::is_redirect;
use crate::route_aware_redirect::redirect_url;
use crate::route_aware_redirect::remove_sensitive_headers;

const MAX_CACHED_ROUTES: usize = 16;

/// Reuses transport clients by resolved route while selecting a route for every request URL.
///
/// Request creation stays on the pool so the URL used for PAC or system-proxy resolution cannot
/// differ from the URL that is sent. Redirects are followed through the pool as new requests, so
/// each hop gets its own route decision while connections are still reused by route.
/// Cached transports retain their TLS trust settings; recreate the pool after changing CA roots.
#[derive(Clone)]
pub struct RouteAwareClientPool {
    http_client_factory: HttpClientFactory,
    route_class: ClientRouteClass,
    client_builder: HttpClientBuilder,
    force_direct: bool,
    clients: RouteClientCache,
}

/// A transport cache is private to one set of effective client settings. Only
/// concrete routes enter it; ordered plans are cheap facades over this cache.
#[derive(Clone)]
pub(crate) struct RouteClientCache {
    settings: Arc<RouteClientSettings>,
    state: Arc<Mutex<CachedRouteClients>>,
}

struct RouteClientSettings {
    factory: HttpClientFactory,
    route_class: ClientRouteClass,
    builder: HttpClientBuilder,
}

#[derive(Debug, Default)]
struct CachedRouteClients {
    clients: HashMap<OutboundProxyRoute, HttpClient>,
    recency: VecDeque<OutboundProxyRoute>,
    builds: HashMap<OutboundProxyRoute, Weak<tokio::sync::Mutex<()>>>,
}

impl CachedRouteClients {
    fn get(&mut self, route: &OutboundProxyRoute) -> Option<HttpClient> {
        let client = self.clients.get(route)?.clone();
        self.touch(route);
        Some(client)
    }

    fn insert(&mut self, route: OutboundProxyRoute, client: HttpClient) {
        if self.clients.contains_key(&route) {
            self.clients.insert(route.clone(), client);
            self.touch(&route);
            return;
        }
        if self.clients.len() >= MAX_CACHED_ROUTES
            && let Some(route_to_evict) = self.recency.pop_front()
        {
            self.clients.remove(&route_to_evict);
        }
        self.clients.insert(route.clone(), client);
        self.recency.push_back(route);
    }

    fn touch(&mut self, route: &OutboundProxyRoute) {
        if let Some(index) = self.recency.iter().position(|cached| cached == route) {
            self.recency.remove(index);
        }
        self.recency.push_back(route.clone());
    }
}

impl RouteClientCache {
    pub(crate) fn new(
        factory: HttpClientFactory,
        route_class: ClientRouteClass,
        builder: HttpClientBuilder,
    ) -> Self {
        Self {
            settings: Arc::new(RouteClientSettings { factory, route_class, builder }),
            state: Arc::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CachedRouteClients> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Also used for the first route of a synchronously built fixed facade,
    /// before that private cache is exposed to any requests.
    pub(crate) fn build_concrete(
        &self,
        route: &OutboundProxyRoute,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        let settings = &self.settings;
        let client = settings.builder.clone().build_for_resolved_route(
            &settings.factory,
            settings.route_class,
            route,
        )?;
        self.state().insert(route.clone(), client.clone());
        Ok(client)
    }

    pub(crate) async fn select(
        &self,
        route: &OutboundProxyRoute,
        deadline: Option<Instant>,
    ) -> Result<HttpClient, RouteAwareRequestError> {
        TransportPreparationPhase::ClientPoolSelection
            .start()
            .observe(self.select_inner(route, deadline))
            .await
    }

    async fn select_inner(
        &self,
        route: &OutboundProxyRoute,
        deadline: Option<Instant>,
    ) -> Result<HttpClient, RouteAwareRequestError> {
        let started = std::time::Instant::now();
        check_deadline(deadline)?;
        let build_lock = {
            let mut state = self.state();
            if let Some(client) = state.get(route) {
                trace_client_selection(started.elapsed(), true);
                return Ok(client);
            }
            state.builds.retain(|_, lock| lock.strong_count() != 0);
            if let Some(lock) = state.builds.get(route).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                state.builds.insert(route.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let build_guard = before_deadline(deadline, build_lock.lock_owned()).await?;
        check_deadline(deadline)?;
        if let Some(client) = self.state().get(route) {
            trace_client_selection(started.elapsed(), true);
            return Ok(client);
        }

        let cache = self.clone();
        let route = route.clone();
        check_deadline(deadline)?;
        let worker = tokio::task::spawn_blocking(move || -> Result<_, RouteAwareRequestError> {
            // A cancelled waiter must not allow another build before this
            // worker finishes or publishes. A queued worker can skip stale work.
            let _guard = build_guard;
            check_deadline(deadline)?;
            cache.build_concrete(&route).map_err(|error| RouteAwareClientPoolError::Build(error).into())
        });
        let client = before_deadline(deadline, worker)
            .await?
            .map_err(RouteAwareClientPoolError::BuildTask)??;
        trace_client_selection(started.elapsed(), false);
        Ok(client)
    }
}

pub(crate) fn check_deadline(deadline: Option<Instant>) -> Result<(), RouteAwareRequestError> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(RouteAwareRequestError::Timeout);
    }
    Ok(())
}

pub(crate) async fn before_deadline<F: Future>(
    deadline: Option<Instant>,
    future: F,
) -> Result<F::Output, RouteAwareRequestError> {
    check_deadline(deadline)?;
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| RouteAwareRequestError::Timeout),
        None => Ok(future.await),
    }
}

impl fmt::Debug for RouteAwareClientPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RouteAwareClientPool")
            .field("http_client_factory", &self.http_client_factory)
            .field("route_class", &self.route_class)
            .finish_non_exhaustive()
    }
}

/// Error returned when selecting a route or constructing its pooled HTTP client.
#[derive(Debug, thiserror::Error)]
pub enum RouteAwareClientPoolError {
    #[error("failed to resolve the outbound proxy route: {0}")]
    Resolve(#[source] io::Error),
    #[error(transparent)]
    Build(#[from] BuildRouteAwareHttpClientError),
    #[error("route-aware HTTP client build task failed: {0}")]
    BuildTask(#[source] tokio::task::JoinError),
}

/// Error returned while building, routing, or sending a route-aware request.
#[derive(Debug, thiserror::Error)]
pub enum RouteAwareRequestError {
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    #[error(transparent)]
    Route(#[from] RouteAwareClientPoolError),
    #[error("failed to build route-aware request: {0}")]
    Build(String),
    #[error("redirect target uses unsupported URL scheme: {0}")]
    UnsupportedRedirectScheme(String),
    #[error("redirect target refused by the request's redirect filter")]
    RedirectRefused,
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("route-aware request timed out")]
    Timeout,
}

impl RouteAwareRequestError {
    /// Bounded diagnostic category, never containing URLs, credentials, paths or resolver text.
    pub fn safe_category(&self) -> &'static str {
        match self {
            Self::Route(RouteAwareClientPoolError::Resolve(_)) => "route_resolution",
            Self::Route(RouteAwareClientPoolError::Build(
                BuildRouteAwareHttpClientError::CustomCa(_),
            )) => "local_ca_configuration",
            Self::Route(RouteAwareClientPoolError::Build(
                BuildRouteAwareHttpClientError::InvalidProxyConfig { .. },
            )) => "local_proxy_configuration",
            Self::Route(RouteAwareClientPoolError::Build(
                BuildRouteAwareHttpClientError::OrderedProxyRoutesRequireFacade,
            )) => "local_proxy_configuration",
            Self::Route(RouteAwareClientPoolError::BuildTask(_)) => "local_client_construction",
            Self::Build(_) => "request_validation",
            Self::UnsupportedRedirectScheme(_) | Self::RedirectRefused | Self::TooManyRedirects => {
                "redirect_policy"
            }
            Self::Timeout => "deadline",
            Self::Request(error) if error.is_timeout() => "deadline",
            Self::Request(error) if error.is_connect() => "connection",
            Self::Request(_) => "request_unknown",
        }
    }

    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Request(error) => error.status(),
            Self::Route(_)
            | Self::Build(_)
            | Self::UnsupportedRedirectScheme(_)
            | Self::RedirectRefused
            | Self::TooManyRedirects
            | Self::Timeout => None,
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout) || matches!(self, Self::Request(error) if error.is_timeout())
    }

    pub fn is_connect(&self) -> bool {
        matches!(self, Self::Request(error) if error.is_connect())
    }

    pub fn is_body(&self) -> bool {
        matches!(self, Self::Request(error) if error.is_body())
    }

    pub fn is_request(&self) -> bool {
        matches!(self, Self::Request(error) if error.is_request())
    }

    /// Removes a request URL from the underlying transport error before it is logged or returned.
    ///
    /// Use this for requests whose URL can contain credentials, such as signed blob uploads.
    pub fn without_url(self) -> Self {
        match self {
            Self::Request(error) => Self::Request(error.without_url()),
            other => other,
        }
    }
}

#[must_use = "requests are not sent unless `send` is awaited"]
pub struct RouteAwareRequestBuilder {
    pool: RouteAwareClientPool,
    request: Result<reqwest::Request, RouteAwareRequestError>,
    redirect_filter: Option<RedirectFilter>,
    deadline: Option<Instant>,
}

type RedirectFilter = Arc<dyn Fn(&reqwest::Url) -> bool + Send + Sync>;

impl fmt::Debug for RouteAwareRequestBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = self.request.as_ref().ok();
        formatter
            .debug_struct("RouteAwareRequestBuilder")
            .field("pool", &self.pool)
            .field("method", &request.map(reqwest::Request::method))
            .field("url", &request.map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl RouteAwareRequestBuilder {
    fn new<U>(pool: RouteAwareClientPool, method: Method, url: U) -> Self
    where
        U: IntoUrl,
    {
        let request = url
            .into_url()
            .map_err(RouteAwareRequestError::Request)
            .and_then(|url| {
                validate_request_url(&url)?;
                Ok(reqwest::Request::new(method, url))
            });
        Self {
            pool,
            request,
            redirect_filter: None,
            deadline: None,
        }
    }

    /// Restricts the redirect targets this request may follow.
    ///
    /// The filter runs for every redirect hop the pool would follow, after the pool's own
    /// `http`/`https` check and before that hop is routed or sent. A refused target fails the
    /// request with [`RouteAwareRequestError::RedirectRefused`], so nothing (including a signed
    /// path or query) is sent to it. Requests without a filter, and pools that do not follow
    /// redirects, are unaffected.
    pub fn redirect_filter<F>(mut self, allow: F) -> Self
    where
        F: Fn(&reqwest::Url) -> bool + Send + Sync + 'static,
    {
        self.redirect_filter = Some(Arc::new(allow));
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        if let Ok(request) = &mut self.request {
            request.headers_mut().extend(headers);
        }
        self
    }

    pub fn header<K, V>(mut self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        if let Ok(request) = &mut self.request {
            let header = HeaderName::try_from(key)
                .map_err(Into::into)
                .and_then(|key| {
                    HeaderValue::try_from(value)
                        .map(|value| (key, value))
                        .map_err(Into::into)
                });
            match header {
                Ok((key, value)) => {
                    request.headers_mut().append(key, value);
                }
                Err(error) => {
                    self.request = Err(RouteAwareRequestError::Build(error.to_string()));
                }
            }
        }
        self
    }

    /// Sets a timeout for the request as a whole.
    ///
    /// The budget starts before outbound-route resolution and covers selecting or constructing a
    /// pooled client, establishing a connection, sending the request, and awaiting the response.
    /// Use [`HttpClientBuilder::connect_timeout`] when only connection establishment should be
    /// bounded.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        if let Ok(request) = &mut self.request {
            *request.timeout_mut() = Some(timeout);
        }
        self
    }

    /// Caps this send at a caller-owned absolute cutoff, including route lookup,
    /// redirects, and transport polling. A shorter relative timeout still applies.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn json<T>(mut self, value: &T) -> Self
    where
        T: ?Sized + Serialize,
    {
        if let Ok(request) = &mut self.request {
            match serde_json::to_vec(value) {
                Ok(body) => {
                    if !request.headers().contains_key(CONTENT_TYPE) {
                        request
                            .headers_mut()
                            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    }
                    *request.body_mut() = Some(body.into());
                }
                Err(error) => {
                    self.request = Err(RouteAwareRequestError::Build(error.to_string()));
                }
            }
        }
        self
    }

    /// Appends URL query pairs to the request.
    pub fn query<K, V>(mut self, query: &[(K, V)]) -> Self
    where
        K: AsRef<str>,
        V: ToString,
    {
        if let Ok(request) = &mut self.request {
            let mut pairs = request.url_mut().query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key.as_ref(), &value.to_string());
            }
        }
        self
    }

    pub fn body<B>(mut self, body: B) -> Self
    where
        B: Into<reqwest::Body>,
    {
        if let Ok(request) = &mut self.request {
            *request.body_mut() = Some(body.into());
        }
        self
    }

    /// Sets a streaming request body without exposing the underlying HTTP implementation.
    pub fn body_stream<S>(mut self, stream: S) -> Self
    where
        S: TryStream + Send + 'static,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        Bytes: From<S::Ok>,
    {
        if let Ok(request) = &mut self.request {
            *request.body_mut() = Some(reqwest::Body::wrap_stream(stream));
        }
        self
    }

    pub async fn send(self) -> Result<reqwest::Response, RouteAwareRequestError> {
        let result = self.send_tracking_initial_connect(None, &mut false).await;
        if result.is_ok() {
            crate::transport::record_headers_received();
        }
        result
    }

    pub(crate) async fn send_tracking_initial_connect(
        self,
        header_deadline: Option<Instant>,
        initial_request_not_sent: &mut bool,
    ) -> Result<reqwest::Response, RouteAwareRequestError> {
        self.pool
            .send(
                self.request?,
                self.redirect_filter,
                self.deadline,
                header_deadline,
                initial_request_not_sent,
            )
            .await
    }
}

impl RouteAwareClientPool {
    /// Effective routing policy shared with non-HTTP transports owned by this pool's component.
    pub fn http_client_factory(&self) -> &HttpClientFactory {
        &self.http_client_factory
    }

    pub(crate) fn configured_timeout(&self) -> Option<Duration> {
        self.client_builder.configured_timeout()
    }

    pub fn outbound_proxy_policy(&self) -> OutboundProxyPolicy {
        self.http_client_factory.outbound_proxy_policy()
    }

    /// Creates a pool with the shared default HTTP transport settings.
    pub fn new(http_client_factory: HttpClientFactory, route_class: ClientRouteClass) -> Self {
        Self::with_builder(http_client_factory, route_class, HttpClientBuilder::new())
    }

    /// Creates a pool that returns redirect responses without following them.
    ///
    /// This applies both when reqwest owns redirect handling and when the pool follows redirects
    /// manually so each hop can receive its own proxy-route decision.
    pub fn new_without_redirects(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new().without_redirects(),
        )
    }

    /// Creates a no-redirect pool without request URL or response-header diagnostics.
    pub fn new_without_redirects_or_request_logging(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new()
                .without_redirects()
                .without_request_logging(),
        )
    }

    /// Creates a pool whose clients limit only connection establishment.
    ///
    /// The timeout applies to every client built for a resolved route, including redirect hops.
    pub fn with_connect_timeout(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
        connect_timeout: Duration,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new().connect_timeout(connect_timeout),
        )
    }

    /// Creates a route-aware pool from caller-owned transport defaults.
    ///
    /// The builder is cloned for every resolved route, so default headers, cookie stores, custom
    /// CAs, and logging policy remain consistent while transport connections are reused.
    pub fn with_builder(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
        client_builder: HttpClientBuilder,
    ) -> Self {
        let clients = RouteClientCache::new(
            http_client_factory.clone(),
            route_class,
            client_builder.clone().without_redirects(),
        );
        Self {
            http_client_factory,
            route_class,
            client_builder,
            force_direct: false,
            clients,
        }
    }

    /// Forces direct routing without native or environment discovery (for sandboxed owners).
    pub fn with_direct_routing(mut self) -> Self {
        self.force_direct = true;
        self
    }

    /// Creates a pool with the shared defaults but without URL or response-header diagnostics.
    pub fn new_without_request_logging(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new().without_request_logging(),
        )
    }

    /// Creates a pool that retains the Cloudflare cookies required by ChatGPT endpoints.
    pub fn with_chatgpt_cloudflare_cookies(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new().with_chatgpt_cloudflare_cookie_store(),
        )
    }

    /// Creates a no-redirect pool that retains the Cloudflare cookies required by ChatGPT
    /// endpoints.
    pub fn with_chatgpt_cloudflare_cookies_without_redirects(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new()
                .with_chatgpt_cloudflare_cookie_store()
                .without_redirects(),
        )
    }

    /// Creates a no-redirect ChatGPT Cloudflare-cookie pool without request diagnostics.
    pub fn with_chatgpt_cloudflare_cookies_without_redirects_or_request_logging(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new()
                .with_chatgpt_cloudflare_cookie_store()
                .without_redirects()
                .without_request_logging(),
        )
    }

    /// Creates a ChatGPT Cloudflare-cookie pool without URL or response-header diagnostics.
    pub fn with_chatgpt_cloudflare_cookies_without_request_logging(
        http_client_factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Self {
        Self::with_builder(
            http_client_factory,
            route_class,
            HttpClientBuilder::new()
                .with_chatgpt_cloudflare_cookie_store()
                .without_request_logging(),
        )
    }

    pub fn get<U>(&self, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::GET, url)
    }

    pub fn post<U>(&self, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::POST, url)
    }

    pub fn put<U>(&self, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::PUT, url)
    }

    pub fn delete<U>(&self, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::DELETE, url)
    }

    pub fn request<U>(&self, method: Method, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        RouteAwareRequestBuilder::new(self.clone(), method, url)
    }

    /// Resolves and caches the concrete transport client for an endpoint URL.
    ///
    /// This is intended for higher-level API clients that own request encoding but still need
    /// the configured outbound-proxy route and thread-scoped transport reuse.
    pub async fn client_for_url(&self, url: &str) -> Result<HttpClient, RouteAwareRequestError> {
        validate_request_url(&into_reqwest_url(url)?)?;
        let (route, _) = self.resolve_route(url, None, None).await?;
        self.client_for_route(&route, None).await
    }



    async fn send(
        &self,
        mut request: reqwest::Request,
        redirect_filter: Option<RedirectFilter>,
        absolute_deadline: Option<Instant>,
        header_deadline: Option<Instant>,
        initial_request_not_sent: &mut bool,
    ) -> Result<reqwest::Response, RouteAwareRequestError> {
        let request_method = request.method().clone();
        self.client_builder
            .apply_default_headers(request.headers_mut());
        let request_url = request.url().to_string();
        let follows_redirects_manually = self.client_builder.follows_redirects();
        let timeout_deadline = request
            .timeout()
            .copied()
            .or(self.client_builder.configured_timeout())
            .and_then(|timeout| Instant::now().checked_add(timeout))
            .into_iter()
            .chain(absolute_deadline)
            .min();
        // The header budget bounds route preparation without shortening the
        // request/body deadline set on the concrete reqwest operation.
        let preparation_deadline = timeout_deadline.into_iter().chain(header_deadline).min();
        let mut redirects = 0;
        let mut refreshed_failed_route = false;
        let mut refreshed_route = None;
        let mut previous_route = None;
        loop {
            check_deadline(preparation_deadline)?;
            let current_url = request.url().clone();
            validate_request_url(&current_url)?;
            let (current_route, decision) = match refreshed_route.take() {
                Some(fresh) => fresh,
                None => self.resolve_route(current_url.as_str(), preparation_deadline, None).await?,
            };
            let client = self.client_for_route(&current_route, preparation_deadline).await?;
            if previous_route
                .as_ref()
                .is_some_and(|previous_route| previous_route != &current_route)
            {
                request.headers_mut().remove(PROXY_AUTHORIZATION);
            }
            previous_route = Some(current_route.clone());
            let redirect_state = follows_redirects_manually
                .then(|| PreparedRedirect::capture(&request));
            let route_replay = (!refreshed_failed_route).then(|| request.try_clone()).flatten();
            // Only final headers are recorded by the owning transport boundary.
            // Every concrete physical attempt is admitted after preparation.
            check_deadline(preparation_deadline)?;
            let response = client.execute_without_request_logging(request, timeout_deadline)
                .await;
            let response = match response {
                Ok(response) => response,
                Err(RouteAwareRequestError::Request(error)) => {
                    // is_connect proves this hop failed before HTTP dispatch.
                    // Retain permanent TLS/configuration errors for the caller.
                    // Refresh OS/PAC authority once after a network change, and
                    // retry only a different route with a replayable body.
                    if error.is_connect()
                        && !crate::is_permanent_connection_error(&error)
                        && !refreshed_failed_route
                        && !self.force_direct
                        && self.http_client_factory.outbound_proxy_policy()
                            == OutboundProxyPolicy::RespectSystemProxy
                    {
                        refreshed_failed_route = true;
                        if let Some(replay) = route_replay {
                            let fresh = self.resolve_route(
                                current_url.as_str(),
                                preparation_deadline,
                                decision,
                            ).await?;
                            if fresh.0 != current_route {
                                refreshed_route = Some(fresh);
                                request = replay;
                                continue;
                            }
                        } else if let Some(decision) = decision {
                            self.http_client_factory
                                .invalidate_cached_proxy_route_if_current(decision);
                        }
                    }
                    if follows_redirects_manually {
                        client.log_error_summary(&request_method, &request_url, &error);
                    } else {
                        client.log_error(&request_method, &request_url, &error);
                    }
                    if redirects == 0 && error.is_connect() {
                        *initial_request_not_sent = true;
                        crate::transport::record_timing(|timing| {
                            timing.initial_request_not_sent = true;
                        });
                    }
                    return Err(error.into());
                }
                Err(error) => return Err(error),
            };
            let status = response.status();
            if !follows_redirects_manually || !is_redirect(status) {
                client.log_response(&request_method, &request_url, &response);
                return Ok(response);
            }
            let Some(next_url) = redirect_url(&response) else {
                if follows_redirects_manually {
                    client.log_response(&request_method, &request_url, &response);
                }
                return Ok(response);
            };
            let Some(redirect_state) = redirect_state else {
                client.log_response(&request_method, &request_url, &response);
                return Ok(response);
            };
            let Some(mut next_request) = redirect_state.into_request(status, next_url)
            else {
                if follows_redirects_manually {
                    client.log_response(&request_method, &request_url, &response);
                }
                return Ok(response);
            };
            let next_request_url = next_request.url().clone();
            if !matches!(next_request_url.scheme(), "http" | "https") {
                return Err(RouteAwareRequestError::UnsupportedRedirectScheme(
                    next_request_url.scheme().to_string(),
                ));
            }
            if redirect_filter
                .as_ref()
                .is_some_and(|allow| !allow(&next_request_url))
            {
                return Err(RouteAwareRequestError::RedirectRefused);
            }
            if redirects >= MAX_REDIRECTS {
                return Err(RouteAwareRequestError::TooManyRedirects);
            }
            remove_sensitive_headers(next_request.headers_mut(), &current_url, &next_request_url);
            insert_referer(next_request.headers_mut(), &current_url, &next_request_url);
            request = next_request;
            redirects += 1;
        }
    }

    async fn resolve_route(
        &self,
        request_url: &str,
        deadline: Option<Instant>,
        failed_decision: Option<ProxyDecisionToken>,
    ) -> Result<(OutboundProxyRoute, Option<ProxyDecisionToken>), RouteAwareRequestError> {
        let start = std::time::Instant::now();
        let result = TransportPreparationPhase::ProxyResolution
            .start()
            .observe(async {
                check_deadline(deadline)?;
                if self.force_direct {
                    return Ok((OutboundProxyRoute::Direct, None));
                }
                if let Some(decision) = failed_decision {
                    self.http_client_factory.invalidate_cached_proxy_route_if_current(decision);
                }
                self.http_client_factory
                    .resolve_proxy_route_with_deadline(request_url.to_string(), deadline)
                    .await
                    .map(|(route, token)| (route, Some(token)))
                    .map_err(|error| {
                        if error.kind() == io::ErrorKind::TimedOut {
                            RouteAwareRequestError::Timeout
                        } else {
                            RouteAwareClientPoolError::Resolve(error).into()
                        }
                    })
            })
            .await;
        if let Ok((route, _)) = &result {
            tracing::debug!(
                event.name = "codex.http.proxy_resolution",
                policy = ?self.http_client_factory.outbound_proxy_policy(),
                route = ?route,
                destination_port = reqwest::Url::parse(request_url).ok().and_then(|url| url.port_or_known_default()),
                duration_us = start.elapsed().as_micros() as u64,
                refreshed = failed_decision.is_some(),
                provenance = "route_resolver_boundary",
            );
        }
        result
    }

    async fn client_for_route(
        &self,
        route: &OutboundProxyRoute,
        deadline: Option<Instant>,
    ) -> Result<HttpClient, RouteAwareRequestError> {
        let OutboundProxyRoute::Fallback { routes } = route else {
            return self.clients.select(route, deadline).await;
        };
        let (primary, remaining) = crate::client_builder::split_fallback_routes(
            routes, self.route_class,
        ).map_err(RouteAwareClientPoolError::Build)?;
        let client = self.clients.select(primary, deadline).await?;
        Ok(client.with_fallbacks(
            primary, remaining, self.clients.clone(), self.client_builder.configured_timeout(),
        ))
    }
}

fn into_reqwest_url(url: impl IntoUrl) -> reqwest::Result<reqwest::Url> {
    url.into_url()
}

fn validate_request_url(url: &reqwest::Url) -> Result<(), RouteAwareRequestError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RouteAwareRequestError::Build(
            "URL userinfo is unsupported for route-aware requests; use an explicit Authorization header".into(),
        ));
    }
    Ok(())
}

fn trace_client_selection(duration: Duration, client_cache_hit: bool) {
    // A reused client is not proof of a reused socket.
    tracing::debug!(
        event.name = "codex.http.client_pool_selection",
        duration_us = duration.as_micros() as u64,
        client_cache_hit,
        provenance = "route_client_pool",
    );
}
