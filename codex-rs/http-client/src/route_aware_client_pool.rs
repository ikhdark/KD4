//! Selecting a route per hop and sending through the pooled client.

use std::fmt;
use std::future::Future;
use std::time::Duration;

use http::Method;
use http::header::PROXY_AUTHORIZATION;
use reqwest::IntoUrl;
use tokio::time::Instant;

use crate::ClientRouteClass;
use crate::HttpClientBuilder;
use crate::HttpClientFactory;
use crate::OutboundProxyRoute;
use crate::transport::TransportPreparationPhase;
use crate::route_aware_redirect::MAX_REDIRECTS;
use crate::route_aware_redirect::PreparedRedirect;
use crate::route_aware_redirect::apply_redirect_headers;

mod cache;
mod request_builder;
mod request_error;

pub(crate) use cache::RouteClientCache;
pub use request_builder::RouteAwareRequestBuilder;
pub use request_error::RouteAwareClientPoolError;
pub use request_error::RouteAwareRequestError;
use request_builder::RedirectFilter;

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
    clients: RouteClientCache,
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

impl RouteAwareClientPool {
    /// Scoped factory shared with non-HTTP transports owned by this pool's component.
    pub fn http_client_factory(&self) -> &HttpClientFactory {
        &self.http_client_factory
    }

    pub(crate) fn configured_timeout(&self) -> Option<Duration> {
        self.client_builder.configured_timeout(None)
    }

    /// Creates a pool with the shared default HTTP transport settings.
    pub fn new(http_client_factory: HttpClientFactory, route_class: ClientRouteClass) -> Self {
        Self::with_builder(http_client_factory, route_class, HttpClientBuilder::new())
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
            route_class,
            client_builder.clone().without_redirects(),
        );
        Self {
            http_client_factory,
            route_class,
            client_builder,
            clients,
        }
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

    pub fn head<U>(&self, url: U) -> RouteAwareRequestBuilder
    where
        U: IntoUrl,
    {
        self.request(Method::HEAD, url)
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

    /// Prepares a destination asynchronously without exposing a pinned transport.
    pub async fn client_for_url(&self, url: &str) -> Result<Self, RouteAwareRequestError> {
        validate_request_url(&into_reqwest_url(url)?)?;
        let route = self.resolve_route(url, None).await?;
        self.clients.select(&route, None).await?;
        Ok(self.clone())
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
            .or(self.configured_timeout())
            .and_then(|timeout| Instant::now().checked_add(timeout))
            .into_iter()
            .chain(absolute_deadline)
            .min();
        // The header budget bounds route preparation without shortening the
        // request/body deadline set on the concrete reqwest operation.
        let preparation_deadline = timeout_deadline.into_iter().chain(header_deadline).min();
        let mut redirects = 0;
        loop {
            check_deadline(preparation_deadline)?;
            let current_url = request.url().clone();
            validate_request_url(&current_url)?;
            let current_route = self.resolve_route(current_url.as_str(), preparation_deadline).await?;
            let client = self.clients.select(&current_route, preparation_deadline).await?;
            // Only the transport may inject credentials from the selected proxy
            // authority. Caller headers cannot attest where they would be safe.
            request.headers_mut().remove(PROXY_AUTHORIZATION);
            let redirect_state = follows_redirects_manually
                .then(|| PreparedRedirect::capture(&request));
            // Only final headers are recorded by the owning transport boundary.
            // Every concrete physical attempt is admitted after preparation.
            check_deadline(preparation_deadline)?;
            let response = client.execute_without_request_logging(request, timeout_deadline)
                .await;
            let response = match response {
                Ok(response) => response,
                Err(RouteAwareRequestError::Request(error)) => {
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
            let Some(mut next_request) = redirect_state.and_then(|state| state.into_request(&response))
            else {
                client.log_response(&request_method, &request_url, &response);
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
            apply_redirect_headers(next_request.headers_mut(), &current_url, &next_request_url);
            request = next_request;
            redirects += 1;
        }
    }

    async fn resolve_route(
        &self,
        request_url: &str,
        deadline: Option<Instant>,
    ) -> Result<OutboundProxyRoute, RouteAwareRequestError> {
        let start = std::time::Instant::now();
        let result = TransportPreparationPhase::ProxyResolution
            .start()
            .observe(async {
                check_deadline(deadline)?;
                self.http_client_factory
                    .resolve_proxy_route_with_deadline(request_url.to_string(), deadline)
                    .await
                    .map_err(RouteAwareRequestError::from_proxy_resolution)
            })
            .await;
        if let Ok(route) = &result {
            tracing::debug!(
                event.name = "codex.http.proxy_resolution",
                route = ?route,
                destination_port = reqwest::Url::parse(request_url).ok().and_then(|url| url.port_or_known_default()),
                duration_us = start.elapsed().as_micros() as u64,
                provenance = "route_resolver_boundary",
            );
        }
        result
    }

}

pub(crate) fn into_reqwest_url(url: impl IntoUrl) -> reqwest::Result<reqwest::Url> {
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
