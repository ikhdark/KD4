//! Blocking HTTP facade for synchronous product surfaces.

use std::io;
use std::io::Read;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use http::HeaderMap;
use http::Method;
use http::StatusCode;

use crate::BuildCustomCaTransportError;
use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClientFactory;
use crate::HttpError;
use crate::OutboundProxyRoute;
use crate::RouteAwareClientPoolError;
use crate::RouteAwareRequestError;
use crate::client_builder::CONNECT_BUDGET;
use crate::client_builder::MAX_IDLE_CONNECTIONS_PER_ORIGIN;
use crate::client_builder::MAX_IDLE_ORIGINS_PER_CLIENT;
use crate::custom_ca::CustomCaPolicy;
use crate::custom_ca::build_blocking_reqwest_client_with_custom_ca_policy;
use crate::custom_ca::validate_reqwest_client_with_custom_ca_policy;
use crate::outbound_proxy::build_proxy;
use crate::route_aware_redirect::MAX_REDIRECTS;
use crate::route_aware_redirect::insert_referer;
use crate::route_aware_redirect::is_redirect;
use crate::route_aware_redirect::remove_sensitive_headers;

// Match the default of reqwest's blocking transport, across all redirect hops.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Configures a blocking client without exposing the underlying transport.
pub struct BlockingHttpClientBuilder {
    follow_redirects: bool,
    connect_timeout: Option<Duration>,
    request_timeout: Option<Option<Duration>>,
    tls_certs_only: Option<Vec<reqwest::Certificate>>,
    identity: Option<reqwest::Identity>,
    https_only: bool,
}

impl BlockingHttpClientBuilder {
    pub fn new() -> Self {
        Self {
            follow_redirects: true,
            connect_timeout: None,
            request_timeout: None,
            tls_certs_only: None,
            identity: None,
            https_only: false,
        }
    }

    pub fn without_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }

    /// Limits only connection establishment, not the response stream.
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
    pub fn tls_certs_only_pem(mut self, pem: &[u8]) -> Result<Self, io::Error> {
        self.tls_certs_only = Some(crate::custom_ca::parse_explicit_root_certificates(pem)?);
        Ok(self)
    }

    /// Configures a PEM-encoded client certificate and private key identity.
    pub fn identity_pem(mut self, pem: &[u8]) -> Result<Self, HttpError> {
        self.identity = Some(reqwest::Identity::from_pem(pem)?);
        Ok(self)
    }

    pub fn https_only(mut self, enabled: bool) -> Self {
        self.https_only = enabled;
        self
    }

    /// Builds a client that resolves each request and redirect with the supplied factory.
    pub fn build(
        self,
        factory: HttpClientFactory,
        route_class: ClientRouteClass,
    ) -> Result<BlockingHttpClient, BuildCustomCaTransportError> {
        // Keep invalid CA and TLS settings visible at construction, without creating an
        // outbound transport before the destination has been resolved.
        let mut validation = reqwest::Client::builder().no_proxy().https_only(self.https_only);
        if let Some(certificates) = &self.tls_certs_only {
            validation = validation.tls_certs_only(certificates.clone());
        }
        if let Some(identity) = &self.identity {
            validation = validation.identity(identity.clone());
        }
        validate_reqwest_client_with_custom_ca_policy(validation, self.custom_ca_policy())?;

        Ok(BlockingHttpClient {
            inner: Arc::new(BlockingClientState {
                factory,
                route_class,
                settings: self,
                transport: Mutex::new(None),
            }),
        })
    }

    fn custom_ca_policy(&self) -> CustomCaPolicy {
        if self.tls_certs_only.is_some() {
            CustomCaPolicy::ExplicitRootSet
        } else {
            CustomCaPolicy::HonorProcessEnvironment
        }
    }

    fn build_transport(
        &self,
        route: &OutboundProxyRoute,
        route_class: ClientRouteClass,
    ) -> Result<reqwest::blocking::Client, BuildRouteAwareHttpClientError> {
        let mut builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_ORIGIN)
            .pool_max_idle_origins(MAX_IDLE_ORIGINS_PER_CLIENT)
            .connect_budget(Arc::clone(&CONNECT_BUDGET))
            .dns_resolver(Arc::clone(&crate::system_dns::SYSTEM_RESOLVER))
            .https_only(self.https_only);
        if let OutboundProxyRoute::Proxy { url } = route {
            builder = builder.proxy(build_proxy(url, route_class)?);
        }
        if let Some(timeout) = self.connect_timeout {
            builder = builder.connect_timeout(timeout);
        }
        if let Some(timeout) = self.request_timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(certificates) = &self.tls_certs_only {
            builder = builder.tls_certs_only(certificates.clone());
        }
        if let Some(identity) = &self.identity {
            builder = builder.identity(identity.clone());
        }
        Ok(build_blocking_reqwest_client_with_custom_ca_policy(
            builder,
            self.custom_ca_policy(),
        )?)
    }
}

struct BlockingClientState {
    factory: HttpClientFactory,
    route_class: ClientRouteClass,
    settings: BlockingHttpClientBuilder,
    // Keep one pooled transport, as before. Route changes replace it; in-flight
    // requests and streaming responses retain the concrete transport they used.
    transport: Mutex<Option<(OutboundProxyRoute, reqwest::blocking::Client)>>,
}

impl BlockingClientState {
    fn transport(
        &self,
        route: OutboundProxyRoute,
    ) -> Result<reqwest::blocking::Client, RouteAwareRequestError> {
        let mut transport = self
            .transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((current, client)) = transport.as_ref()
            && *current == route
        {
            return Ok(client.clone());
        }
        let client = self
            .settings
            .build_transport(&route, self.route_class)
            .map_err(RouteAwareClientPoolError::Build)?;
        *transport = Some((route, client.clone()));
        Ok(client)
    }

    fn resolve_transport(
        &self,
        url: &reqwest::Url,
        deadline: Option<Instant>,
    ) -> Result<reqwest::blocking::Client, RouteAwareRequestError> {
        remaining_timeout(deadline)?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err(RouteAwareRequestError::Build(
                "blocking HTTP requires an HTTP(S) URL with a host".into(),
            ));
        }
        if self.settings.https_only && url.scheme() != "https" {
            return Err(RouteAwareRequestError::Build(
                "blocking HTTP client requires an HTTPS URL".into(),
            ));
        }
        // The initial request may carry HTTP Basic credentials in URL
        // userinfo. Reqwest translates them into Authorization; they are not
        // part of the URL handed to the proxy resolver.
        let mut destination = url.clone();
        let _ = destination.set_username("");
        let _ = destination.set_password(None);
        let route = self.factory
            .resolve_proxy_route_blocking(destination.as_str(), deadline)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut {
                    RouteAwareRequestError::Timeout
                } else {
                    RouteAwareClientPoolError::Resolve(error).into()
                }
            })?;
        remaining_timeout(deadline)?;
        self.transport(route)
    }
}

fn remaining_timeout(deadline: Option<Instant>) -> Result<Option<Duration>, RouteAwareRequestError> {
    deadline
        .map(|deadline| {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or(RouteAwareRequestError::Timeout)
        })
        .transpose()
}

/// Synchronous HTTP client backed by the repository-owned transport policy.
#[derive(Clone)]
pub struct BlockingHttpClient {
    inner: Arc<BlockingClientState>,
}

impl BlockingHttpClient {
    pub fn get(&self, url: impl AsRef<str>) -> BlockingRequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post(&self, url: impl AsRef<str>) -> BlockingRequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn request(&self, method: Method, url: impl AsRef<str>) -> BlockingRequestBuilder {
        BlockingRequestBuilder {
            client: self.clone(),
            method,
            url: crate::route_aware_client_pool::into_reqwest_url(url.as_ref())
                .map_err(reqwest::Error::without_url),
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
        }
    }
}

#[must_use = "requests are not sent until `send` is called"]
pub struct BlockingRequestBuilder {
    client: BlockingHttpClient,
    method: Method,
    url: Result<reqwest::Url, HttpError>,
    headers: HeaderMap,
    body: Option<bytes::Bytes>,
    timeout: Option<Duration>,
}

impl BlockingRequestBuilder {
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        // Replace pre-existing values for a supplied name, retaining repeats in
        // the supplied map (the same behavior as reqwest's request builder).
        for name in headers.keys() {
            self.headers.remove(name);
        }
        self.headers.extend(headers);
        self
    }

    pub fn body(self, body: impl Into<Vec<u8>>) -> Self {
        self.body_bytes(bytes::Bytes::from(body.into()))
    }

    /// Reuses an immutable encoded payload without copying it into a Vec.
    pub fn body_bytes(mut self, body: bytes::Bytes) -> Self {
        self.body = Some(body);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn send(self) -> Result<BlockingHttpResponse, RouteAwareRequestError> {
        let url = self.url?;
        let state = &self.client.inner;
        let timeout = self
            .timeout
            .or_else(|| state.settings.request_timeout.unwrap_or(Some(DEFAULT_REQUEST_TIMEOUT)));
        let deadline = timeout
            .map(|timeout| {
                Instant::now().checked_add(timeout).ok_or_else(|| {
                    RouteAwareRequestError::Build("blocking HTTP timeout is too large".into())
                })
            })
            .transpose()?;
        let mut client = state.resolve_transport(&url, deadline)?;
        let mut request = client
            .request(self.method, url)
            .headers(self.headers)
            .build()
            .map_err(reqwest::Error::without_url)?;
        *request.body_mut() = self.body.map(Into::into);
        if let Some(deadline) = deadline {
            // Carry the original cutoff across the runtime queue and redirects.
            // The per-hop relative timeout also bounds the synchronous wait.
            request.set_deadline(tokio::time::Instant::from_std(deadline));
        }

        for hop in 0..=MAX_REDIRECTS {
            let current = request.url().clone();
            // Only the concrete proxy selected by the resolver provides proxy
            // authentication; never forward a proxy credential as an origin header.
            request.headers_mut().remove(http::header::PROXY_AUTHORIZATION);
            *request.timeout_mut() = remaining_timeout(deadline)?;
            let replay = if state.settings.follow_redirects {
                request.try_clone()
            } else {
                None
            };
            let response = client.execute(request).map_err(reqwest::Error::without_url)?;
            let Some(mut next_request) = replay else {
                return Ok(BlockingHttpResponse { inner: response });
            };
            let status = response.status();
            let next = is_redirect(status)
                .then(|| {
                    let location = response.headers().get(http::header::LOCATION)?.to_str().ok()?;
                    current.join(location).ok()
                })
                .flatten();
            let Some(mut next) = next else {
                return Ok(BlockingHttpResponse { inner: response });
            };
            if hop == MAX_REDIRECTS {
                return Err(RouteAwareRequestError::TooManyRedirects);
            }
            // Never interpret a redirect's userinfo as new credentials.
            let _ = next.set_username("");
            let _ = next.set_password(None);
            let method = next_request.method_mut();
            if (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
                && *method == Method::POST)
                || status == StatusCode::SEE_OTHER
            {
                if *method != Method::HEAD {
                    *method = Method::GET;
                }
                *next_request.body_mut() = None;
                for header in [
                    http::header::CONTENT_TYPE,
                    http::header::CONTENT_LENGTH,
                    http::header::CONTENT_ENCODING,
                    http::header::TRANSFER_ENCODING,
                ] {
                    next_request.headers_mut().remove(header);
                }
            }
            remove_sensitive_headers(next_request.headers_mut(), &current, &next);
            insert_referer(next_request.headers_mut(), &current, &next);
            drop(response);
            client = state.resolve_transport(&next, deadline)?;
            *next_request.url_mut() = next;
            request = next_request;
        }
        unreachable!("redirect loop returns at its bound")
    }
}

/// Blocking response that preserves streaming reads without exposing reqwest.
pub struct BlockingHttpResponse {
    inner: reqwest::blocking::Response,
}

impl BlockingHttpResponse {
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    pub fn content_length(&self) -> Option<u64> {
        self.inner.content_length()
    }

    pub fn url(&self) -> &str {
        self.inner.url().as_str()
    }

    pub fn error_for_status(self) -> Result<Self, HttpError> {
        self.inner
            .error_for_status()
            .map(|inner| BlockingHttpResponse { inner })
            .map_err(reqwest::Error::without_url)
    }

    pub fn text(self) -> Result<String, HttpError> {
        self.inner.text().map_err(reqwest::Error::without_url)
    }

    pub fn bytes(self) -> Result<bytes::Bytes, HttpError> {
        self.inner.bytes().map_err(reqwest::Error::without_url)
    }
}

impl Default for BlockingHttpClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl Read for BlockingHttpResponse {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buffer)
    }
}

