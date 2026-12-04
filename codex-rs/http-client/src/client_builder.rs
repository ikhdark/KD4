//! HTTP client construction that makes outbound proxy policy explicit.
//!
//! Product traffic should normally enter through [`HttpClientFactory`] for a fixed destination or
//! [`crate::RouteAwareClientPool`] when request and redirect URLs can vary. The remaining direct
//! and transport-default terminals exist only for narrow exceptional or compatibility paths.

use http::HeaderMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use crate::BuildCustomCaTransportError;
use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClient;
use crate::HttpClientFactory;
use crate::OutboundProxyRoute;
use crate::chatgpt_cloudflare_cookies::ChatGptCookieStore;
use crate::client::RequestLogging;
use crate::custom_ca::CustomCaPolicy;
use crate::custom_ca::build_reqwest_client_with_custom_ca_policy;
use crate::custom_ca::validate_reqwest_client_with_custom_ca_policy;
use crate::route_aware_client_pool::RouteClientCache;
use crate::with_chatgpt_cloudflare_cookie_store;

pub(crate) const MAX_IDLE_CONNECTIONS_PER_ORIGIN: usize = 8;
pub(crate) const MAX_IDLE_ORIGINS_PER_CLIENT: usize = 64;
const MAX_CONNECTING: usize = 32;

pub(crate) static CONNECT_BUDGET: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTING)));

/// Configures an [`HttpClient`] without exposing the underlying HTTP implementation.
///
/// Product traffic should prefer [`HttpClientFactory::build_client`] or finish this builder with
/// [`Self::build_respecting_outbound_proxy_policy`]. The remaining terminal methods deliberately
/// bypass the factory and are restricted to documented exceptional or compatibility paths.
#[derive(Clone)]
pub struct HttpClientBuilder {
    default_headers: Option<HeaderMap>,
    follow_redirects: bool,
    track_fallback_redirects: bool,
    connect_timeout: Option<Duration>,
    request_timeout: Option<Option<Duration>>,
    tls_certs_only: Option<Vec<reqwest::Certificate>>,
    identity: Option<reqwest::Identity>,
    https_only: bool,
    chatgpt_cloudflare_cookie_store: bool,
    chatgpt_cookie_store: Option<Arc<ChatGptCookieStore>>,
    request_logging: RequestLogging,
}

impl HttpClientFactory {
    /// Builds an HTTP client for one fixed destination using the configured proxy policy.
    ///
    /// This is the preferred construction path for product traffic that uses a fixed destination.
    /// Use [`crate::RouteAwareClientPool`] instead when request or redirect URLs can vary.
    pub fn build_client(
        &self,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        HttpClientBuilder::new().build_respecting_outbound_proxy_policy(
            self,
            request_url,
            route_class,
        )
    }

    /// Builds a policy-aware client without request URL or response-header diagnostics.
    ///
    /// This has the same routing guidance as [`Self::build_client`].
    pub fn build_client_without_request_logging(
        &self,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        HttpClientBuilder::new()
            .without_request_logging()
            .build_respecting_outbound_proxy_policy(self, request_url, route_class)
    }
}

impl HttpClientBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        self.default_headers = Some(headers);
        self
    }

    pub fn without_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }

    pub(crate) fn follows_redirects(&self) -> bool {
        self.follow_redirects
    }

    pub(crate) fn configured_timeout(&self) -> Option<Duration> {
        self.request_timeout.flatten()
    }

    pub(crate) fn apply_default_headers(&self, headers: &mut HeaderMap) {
        if let Some(defaults) = &self.default_headers {
            crate::client::apply_default_headers(headers, defaults);
        }
    }

    /// Limits only connection establishment, not the request as a whole.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Sets the client-wide request timeout. `None` disables the transport default timeout.
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    pub fn timeout(self, timeout: Duration) -> Self {
        self.request_timeout(Some(timeout))
    }

    /// Replaces the transport root set with the certificates encoded by `pem`.
    ///
    /// Process custom CA environment variables are not added to this exclusive root set.
    pub fn tls_certs_only_pem(mut self, pem: &[u8]) -> Result<Self, std::io::Error> {
        self.tls_certs_only = Some(crate::custom_ca::parse_explicit_root_certificates(pem)?);
        Ok(self)
    }

    /// Configures a PEM-encoded client certificate and private key identity.
    pub fn identity_pem(mut self, pem: &[u8]) -> Result<Self, crate::HttpError> {
        self.identity = Some(reqwest::Identity::from_pem(pem)?);
        Ok(self)
    }

    pub fn https_only(mut self, enabled: bool) -> Self {
        self.https_only = enabled;
        self
    }

    pub fn with_chatgpt_cloudflare_cookie_store(mut self) -> Self {
        self.chatgpt_cloudflare_cookie_store = true;
        self
    }

    /// Uses the factory's configured ChatGPT cookies without changing proxy behavior.
    pub fn with_chatgpt_cookies(mut self, http_client_factory: &HttpClientFactory) -> Self {
        self.chatgpt_cloudflare_cookie_store = true;
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        self
    }

    /// Suppresses request URL and response-header diagnostics.
    pub fn without_request_logging(mut self) -> Self {
        self.request_logging = RequestLogging::Disabled;
        self
    }

    /// Builds a client that honors the [`HttpClientFactory`] outbound proxy policy.
    ///
    /// This is the preferred terminal method for product traffic. The request URL is used to
    /// resolve a concrete direct or proxy route when the factory is configured with
    /// [`crate::OutboundProxyPolicy::RespectSystemProxy`].
    pub fn build_respecting_outbound_proxy_policy(
        mut self,
        http_client_factory: &HttpClientFactory,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        let route = http_client_factory.resolve_proxy_route(request_url);
        if let OutboundProxyRoute::Fallback { routes } = &route {
            let (primary, remaining) = split_fallback_routes(routes, route_class)?;
            let timeout = self.configured_timeout();
            self.track_fallback_redirects = true;
            let cache = RouteClientCache::new(http_client_factory.clone(), route_class, self);
            let primary_client = cache.build_concrete(primary)?;
            return Ok(primary_client.with_fallbacks(primary, remaining, cache, timeout));
        }
        let (builder, request_logging, custom_ca_policy) = self.into_reqwest_parts();
        let inner = http_client_factory.build_reqwest_client_for_resolved_route(
            builder,
            route_class,
            &route,
            custom_ca_policy,
        )?;
        Ok(HttpClient::from_parts(inner, request_logging))
    }

    /// Builds a client for a route that was already resolved by a route-aware caller.
    pub(crate) fn build_for_resolved_route(
        mut self,
        http_client_factory: &HttpClientFactory,
        route_class: ClientRouteClass,
        route: &OutboundProxyRoute,
    ) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        // The facade applies these only to independent requests. Manual redirect hops already
        // carry the defaults that survived redirect transformations.
        let default_headers = self.default_headers.take().unwrap_or_default();
        let (builder, request_logging, custom_ca_policy) = self.into_reqwest_parts();
        let inner = http_client_factory.build_reqwest_client_for_resolved_route(
            builder,
            route_class,
            route,
            custom_ca_policy,
        )?;
        Ok(HttpClient::from_parts(inner, request_logging).with_default_headers(default_headers))
    }

    /// Builds a client that connects directly without using a proxy.
    ///
    /// # Exceptional use only
    ///
    /// This bypasses [`HttpClientFactory`] and is appropriate only when bypassing proxy discovery
    /// is itself required: for example, a hermetic local test fixture, a localhost callback, or
    /// sandbox traffic whose egress routing is handled separately. Ordinary outbound product
    /// traffic must use [`Self::build_respecting_outbound_proxy_policy`] or
    /// [`HttpClientFactory::build_client`].
    pub fn build_direct(self) -> Result<HttpClient, BuildCustomCaTransportError> {
        let (builder, request_logging, custom_ca_policy) = self.into_reqwest_parts();
        build_reqwest_client_with_custom_ca_policy(builder.no_proxy(), custom_ca_policy)
            .map(|inner| HttpClient::from_parts(inner, request_logging))
    }

    /// Builds a client using the transport's default proxy behavior.
    ///
    /// # Compatibility boundary
    ///
    /// This preserves reqwest's built-in proxy selection for callers that have not opted into
    /// route-aware proxy resolution. Custom-CA and client-construction failures are returned to the
    /// caller; this method never retries with a different trust configuration.
    pub fn build_with_transport_default_proxy(
        self,
    ) -> Result<HttpClient, BuildCustomCaTransportError> {
        let (builder, request_logging, custom_ca_policy) = self.into_reqwest_parts();
        build_reqwest_client_with_custom_ca_policy(builder, custom_ca_policy)
            .map(|inner| HttpClient::from_parts(inner, request_logging))
    }

    /// Validates the same fallible direct or transport-default configuration
    /// without creating a request client or connection pool.
    pub fn validate_default_transport_configuration(
        self,
        direct: bool,
    ) -> Result<(), BuildCustomCaTransportError> {
        let (builder, _, custom_ca_policy) = self.into_reqwest_parts();
        let builder = if direct { builder.no_proxy() } else { builder };
        validate_reqwest_client_with_custom_ca_policy(builder, custom_ca_policy)
    }

    /// Builds the same transport-default client without doing native TLS
    /// initialization or reading process CA files on an async runtime worker.
    pub async fn build_with_transport_default_proxy_async(
        self,
    ) -> Result<HttpClient, BuildCustomCaTransportError> {
        tokio::task::spawn_blocking(move || self.build_with_transport_default_proxy())
            .await
            .map_err(BuildCustomCaTransportError::BuildWorker)?
    }

    fn into_reqwest_parts(self) -> (reqwest::ClientBuilder, RequestLogging, CustomCaPolicy) {
        let request_logging = self.request_logging;
        let custom_ca_policy = self.custom_ca_policy();
        (
            self.base_reqwest_builder(),
            request_logging,
            custom_ca_policy,
        )
    }

    fn custom_ca_policy(&self) -> CustomCaPolicy {
        if self.tls_certs_only.is_some() {
            CustomCaPolicy::ExplicitRootSet
        } else {
            CustomCaPolicy::HonorProcessEnvironment
        }
    }

    fn base_reqwest_builder(self) -> reqwest::ClientBuilder {
        let mut builder = reqwest::Client::builder()
            .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_ORIGIN)
            .pool_max_idle_origins(MAX_IDLE_ORIGINS_PER_CLIENT)
            .connect_budget(Arc::clone(&CONNECT_BUDGET))
            .dns_resolver(Arc::clone(&crate::system_dns::SYSTEM_RESOLVER));
        if let Some(default_headers) = self.default_headers {
            builder = builder.default_headers(default_headers);
        }
        if !self.follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        } else if self.track_fallback_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
                crate::client::record_fallback_redirect();
                reqwest::redirect::Policy::default().redirect(attempt)
            }));
        }
        if let Some(connect_timeout) = self.connect_timeout {
            builder = builder.connect_timeout(connect_timeout);
        }
        if let Some(Some(timeout)) = self.request_timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(certificates) = self.tls_certs_only {
            builder = builder.tls_certs_only(certificates);
        }
        if let Some(identity) = self.identity {
            builder = builder.identity(identity);
        }
        builder = builder.https_only(self.https_only);
        if self.chatgpt_cloudflare_cookie_store {
            builder = match self.chatgpt_cookie_store {
                Some(store) => builder.cookie_provider(store),
                None => with_chatgpt_cloudflare_cookie_store(builder),
            };
        }
        builder
    }
}

pub(crate) fn split_fallback_routes(
    routes: &[OutboundProxyRoute],
    route_class: ClientRouteClass,
) -> Result<(&OutboundProxyRoute, &[OutboundProxyRoute]), BuildRouteAwareHttpClientError> {
    // PAC/WPAD bypass has already been applied. Never guess an ambient or
    // per-candidate bypass when deciding whether proxy credentials may follow.
    let (primary, remaining) = routes
        .split_first()
        .ok_or(BuildRouteAwareHttpClientError::InvalidProxyConfig { route_class })?;
    if !is_concrete_fallback_route(primary) {
        return Err(BuildRouteAwareHttpClientError::InvalidProxyConfig { route_class });
    }
    Ok((primary, remaining))
}

pub(crate) fn is_concrete_fallback_route(route: &OutboundProxyRoute) -> bool {
    matches!(route, OutboundProxyRoute::Direct | OutboundProxyRoute::Proxy { no_proxy: None, .. })
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self {
            default_headers: None,
            follow_redirects: true,
            track_fallback_redirects: false,
            connect_timeout: None,
            request_timeout: None,
            tls_certs_only: None,
            identity: None,
            https_only: false,
            chatgpt_cloudflare_cookie_store: false,
            chatgpt_cookie_store: None,
            request_logging: RequestLogging::Enabled,
        }
    }
}

