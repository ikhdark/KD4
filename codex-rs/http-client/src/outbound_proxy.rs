//! Mandatory system routing for outbound HTTP and WebSocket traffic.
//!
//! Loopback is an explicit local destination rule. Otherwise the platform must
//! return a concrete direct or proxy decision. On Windows, a configured PAC
//! URL takes precedence over automatic discovery, then static settings.
//! Only the first system result is used; a failure never activates another
//! setting, candidate, or transport default. Discovery that finds no PAC file
//! is not a result, so static settings or a direct route apply, as in Windows.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::sync::Arc;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[cfg(any(target_os = "windows", target_os = "macos"))]
use tokio::sync::Semaphore;

use http::HeaderValue;

use crate::chatgpt_cloudflare_cookies::ChatGptCookieStore;
use crate::custom_ca::BuildCustomCaTransportError;
use crate::custom_ca::CustomCaPolicy;
use crate::custom_ca::build_reqwest_client_with_custom_ca_policy;
use thiserror::Error;

mod cache;

use cache::cached_system_proxy_decision;
use cache::lookup_system_proxy;
use cache::system_proxy_cache_key;
use cache::system_proxy_resolution_gate;

// Bound native jobs from async callers without serializing distinct destinations.
// The cache's per-key lease suppresses duplicate lookups across sync and async callers.
#[cfg(any(target_os = "windows", target_os = "macos"))]
static ASYNC_SYSTEM_PROXY_CAPACITY: Semaphore = Semaphore::const_new(8);

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// Coarse semantic bucket for the HTTP or WebSocket client being constructed.
///
/// This is not the selected proxy route or a concrete endpoint. It labels the
/// product path that owns the client so proxy-resolution diagnostics can
/// distinguish auth, API, WebSocket, and miscellaneous traffic without exposing
/// endpoint details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientRouteClass {
    /// Login, token refresh/revoke, PAT, and agent identity auth traffic.
    Auth,
    /// First-party API traffic that is not part of the auth flow.
    Api,
    /// WebSocket traffic.
    WebSocket,
    /// Call sites without a more specific route class.
    Other,
}

impl fmt::Display for ClientRouteClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auth => "auth",
            Self::Api => "api",
            Self::WebSocket => "wss",
            Self::Other => "other",
        })
    }
}

/// Coarse failure class for route selection errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteFailureClass {
    ProxyResolutionUnavailable,
    ConnectTimeout,
    ProxyAuthenticationRequired,
    TlsError,
    InvalidProxyConfig,
    InvalidDestination,
    UnsupportedProxyScheme,
    ResolverError,
}

impl fmt::Display for RouteFailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ProxyResolutionUnavailable => "proxy_resolution_unavailable",
            Self::ConnectTimeout => "connect_timeout",
            Self::ProxyAuthenticationRequired => "proxy_407",
            Self::TlsError => "tls_error",
            Self::InvalidProxyConfig => "invalid_proxy_config",
            Self::InvalidDestination => "invalid_destination",
            Self::UnsupportedProxyScheme => "unsupported_proxy_scheme",
            Self::ResolverError => "resolver_error",
        })
    }
}

/// The one concrete route selected for a destination. Proxy authorities and credentials are
/// intentionally redacted from `Debug`.
#[derive(Clone, Hash, PartialEq, Eq)]
pub enum OutboundProxyRoute {
    Direct,
    Proxy { url: String },
}

impl fmt::Debug for OutboundProxyRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => f.write_str("Direct"),
            Self::Proxy { .. } => f
                .debug_struct("Proxy")
                .field("url", &"<redacted>")
                .finish(),
        }
    }
}

/// Builds scoped HTTP clients using mandatory system routing.
///
/// Construct this once from the effective application configuration and carry it with the
/// session or component that owns outbound requests. Individual request paths should supply only
/// their destination and route class rather than selecting routing policy.
#[derive(Clone, Default)]
pub struct HttpClientFactory {
    chatgpt_cookie_store: Option<Arc<ChatGptCookieStore>>,
}

impl PartialEq for HttpClientFactory {
    fn eq(&self, other: &Self) -> bool {
        self
                .chatgpt_cookie_store
                .as_ref()
                .map(|store| store.configured_cookies())
                == other
                    .chatgpt_cookie_store
                    .as_ref()
                    .map(|store| store.configured_cookies())
    }
}

impl Eq for HttpClientFactory {}

impl fmt::Debug for HttpClientFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClientFactory")
            .finish()
    }
}

impl HttpClientFactory {
    pub const fn new() -> Self {
        Self {
            chatgpt_cookie_store: None,
        }
    }

    /// Adds process-scoped cookies to requests made by ChatGPT cookie-store clients.
    pub fn with_chatgpt_cookies(mut self, cookies: impl IntoIterator<Item = HeaderValue>) -> Self {
        let cookies = cookies.into_iter().collect::<Vec<_>>();
        self.chatgpt_cookie_store =
            (!cookies.is_empty()).then(|| Arc::new(ChatGptCookieStore::new(cookies)));
        self
    }

    /// Returns whether ChatGPT cookie-store clients have additional configured cookies.
    pub fn has_chatgpt_cookies(&self) -> bool {
        self.chatgpt_cookie_store.is_some()
    }

    pub(crate) fn chatgpt_cookie_store(&self) -> Option<Arc<ChatGptCookieStore>> {
        self.chatgpt_cookie_store.clone()
    }

    /// Blocking requests share the resolver, cache, and cancellation budget.
    pub(crate) fn resolve_proxy_route_blocking(
        &self,
        request_url: &str,
        deadline: Option<Instant>,
    ) -> io::Result<OutboundProxyRoute> {
        let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if expired() {
            return Err(proxy_resolution_timeout());
        }
        let url = proxy_resolution_url(request_url);
        let origin = RequestOrigin::parse(&url)
            .ok_or_else(|| resolution_error(RouteFailureClass::InvalidDestination))?;
        if origin.is_loopback() {
            return Ok(OutboundProxyRoute::Direct);
        }

        let key = system_proxy_cache_key(&url);
        let resolved = if let Some(resolved) = cached_system_proxy_decision(&key) {
            resolved
        } else {
            let _lease = system_proxy_resolution_gate(key).acquire_sync(deadline)?;
            match cached_system_proxy_decision(&key) {
                Some(resolved) => resolved,
                None => lookup_system_proxy(key, &url, &origin, &expired)
                    .ok_or_else(proxy_resolution_timeout)?,
            }
        };
        if expired() {
            return Err(proxy_resolution_timeout());
        }
        route_from_system_decision(resolved).map_err(resolution_error)
    }

    /// Resolves one system route within the caller's connection deadline.
    #[doc(hidden)]
    pub async fn resolve_proxy_route_with_deadline(
        &self,
        request_url: String,
        deadline: Option<tokio::time::Instant>,
    ) -> io::Result<OutboundProxyRoute> {
        check_resolution_deadline(deadline)?;
        let request_url = proxy_resolution_url(&request_url);
        let origin = RequestOrigin::parse(&request_url)
            .ok_or_else(|| resolution_error(RouteFailureClass::InvalidDestination))?;
        // Local IPC and local model servers must never send traffic through a proxy.
        if origin.is_loopback() {
            return Ok(OutboundProxyRoute::Direct);
        }
        let key = system_proxy_cache_key(&request_url);
        let resolved = if let Some(resolved) = cached_system_proxy_decision(&key) {
            resolved
        } else {
            let gate = system_proxy_resolution_gate(key);
            let lease = with_resolution_deadline(deadline, gate.acquire_async()).await?;
            check_resolution_deadline(deadline)?;
            if let Some(resolved) = cached_system_proxy_decision(&key) {
                resolved
            } else {
                #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                {
                    let _lease = lease;
                    lookup_system_proxy(key, &request_url, &origin, &|| false)
                        .ok_or_else(proxy_resolution_interrupted)?
                }
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                {
                    let permit =
                        with_resolution_deadline(deadline, ASYNC_SYSTEM_PROXY_CAPACITY.acquire())
                            .await?
                            .map_err(io::Error::other)?;
                    check_resolution_deadline(deadline)?;
                    let mut cancel = CancelSystemProxyLookup::default();
                    let cancelled = Arc::clone(&cancel.cancelled);
                    let request_url = request_url.into_owned();
                    let worker = tokio::task::spawn_blocking(move || {
                        // Keep custody until native work has either finished or been cancelled.
                        let (_lease, _permit) = (lease, permit);
                        let is_cancelled = || {
                            cancelled.load(Ordering::Acquire)
                                || check_resolution_deadline(deadline).is_err()
                        };
                        lookup_system_proxy(key, &request_url, &origin, &is_cancelled)
                    });
                    cancel.worker = Some(worker.abort_handle());
                    let resolved = with_resolution_deadline(deadline, worker)
                        .await?
                        .map_err(io::Error::other)?;
                    check_resolution_deadline(deadline)?;
                    resolved.ok_or_else(proxy_resolution_interrupted)?
                }
            }
        };
        check_resolution_deadline(deadline)?;
        route_from_system_decision(resolved).map_err(resolution_error)
    }

    pub(crate) fn build_reqwest_client_for_resolved_route(
        &self,
        builder: reqwest::ClientBuilder,
        route_class: ClientRouteClass,
        route: &OutboundProxyRoute,
        custom_ca_policy: CustomCaPolicy,
    ) -> Result<reqwest::Client, BuildRouteAwareHttpClientError> {
        let builder = configure_builder_for_resolved_route(builder, route_class, route)?;
        build_reqwest_client_with_custom_ca_policy(builder, custom_ca_policy).map_err(Into::into)
    }
}

fn route_from_system_decision(
    decision: SystemProxyDecision,
) -> Result<OutboundProxyRoute, RouteFailureClass> {
    match decision {
        SystemProxyDecision::Direct => Ok(OutboundProxyRoute::Direct),
        SystemProxyDecision::Proxy { url } => Ok(OutboundProxyRoute::Proxy { url }),
        SystemProxyDecision::Unavailable { failure } => {
            tracing::debug!(proxy_resolution_failure = %failure, "system proxy route unavailable");
            Err(failure)
        }
    }
}

fn resolution_error(failure: RouteFailureClass) -> io::Error {
    let kind = match failure {
        RouteFailureClass::ConnectTimeout => io::ErrorKind::TimedOut,
        RouteFailureClass::InvalidDestination => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("system proxy resolution failed: {failure}"))
}

fn proxy_resolution_url(request_url: &str) -> Cow<'_, str> {
    let Some((scheme, suffix)) = request_url.split_once("://") else {
        return Cow::Borrowed(request_url);
    };
    if scheme.eq_ignore_ascii_case("wss") {
        Cow::Owned(format!("https://{suffix}"))
    } else if scheme.eq_ignore_ascii_case("ws") {
        Cow::Owned(format!("http://{suffix}"))
    } else {
        Cow::Borrowed(request_url)
    }
}

/// Error while building a resolver-aware reqwest client.
#[derive(Debug, Error)]
pub enum BuildRouteAwareHttpClientError {
    #[error(transparent)]
    CustomCa(#[from] BuildCustomCaTransportError),

    #[error("Failed to configure outbound proxy selected for {route_class}")]
    InvalidProxyConfig { route_class: ClientRouteClass },
}

impl From<BuildRouteAwareHttpClientError> for io::Error {
    fn from(error: BuildRouteAwareHttpClientError) -> Self {
        match error {
            BuildRouteAwareHttpClientError::CustomCa(error) => error.into(),
            BuildRouteAwareHttpClientError::InvalidProxyConfig { .. } => io::Error::other(error),
        }
    }
}

fn configure_builder_for_resolved_route(
    builder: reqwest::ClientBuilder,
    route_class: ClientRouteClass,
    route: &OutboundProxyRoute,
) -> Result<reqwest::ClientBuilder, BuildRouteAwareHttpClientError> {
    let builder = builder.no_proxy();
    match route {
        OutboundProxyRoute::Direct => Ok(builder),
        OutboundProxyRoute::Proxy { url } => Ok(builder.proxy(build_proxy(url, route_class)?)),
    }
}

pub(crate) fn build_proxy(
    url: &str,
    route_class: ClientRouteClass,
) -> Result<reqwest::Proxy, BuildRouteAwareHttpClientError> {
    reqwest::Proxy::all(url).map_err(|_| BuildRouteAwareHttpClientError::InvalidProxyConfig {
        route_class,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
struct RequestOrigin {
    scheme: String,
    host: String,
    port: u16,
}

impl RequestOrigin {
    fn parse(request_url: &str) -> Option<Self> {
        let url = reqwest::Url::parse(request_url).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.port() == Some(0)
            || !url.username().is_empty() || url.password().is_some()
        {
            return None;
        }
        let scheme = url.scheme().to_owned();
        let host = url.host_str()?.trim_matches(['[', ']']).to_ascii_lowercase();
        let port = url.port_or_known_default()?;
        Some(Self { scheme, host, port })
    }

    fn is_loopback(&self) -> bool {
        matches!(self.host.as_str(), "localhost" | "localhost.")
            || self.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SystemProxyDecision {
    Direct,
    Proxy { url: String },
    Unavailable { failure: RouteFailureClass },
}

#[cfg(target_os = "macos")]
fn resolve_platform_system_proxy(
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    macos::resolve(request_url, origin, is_cancelled)
}

#[cfg(target_os = "windows")]
fn resolve_platform_system_proxy(
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    windows::resolve(request_url, origin, is_cancelled)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn resolve_platform_system_proxy(
    _request_url: &str,
    _origin: &RequestOrigin,
    _is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    SystemProxyDecision::Unavailable {
        failure: RouteFailureClass::ProxyResolutionUnavailable,
    }
}

fn check_resolution_deadline(deadline: Option<tokio::time::Instant>) -> io::Result<()> {
    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
        Err(proxy_resolution_timeout())
    } else {
        Ok(())
    }
}

fn proxy_resolution_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "system proxy resolution deadline expired")
}

fn proxy_resolution_interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "system proxy resolution cancelled")
}

async fn with_resolution_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    work: impl std::future::Future<Output = T>,
) -> io::Result<T> {
    check_resolution_deadline(deadline)?;
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, work)
            .await
            .map_err(|_| proxy_resolution_timeout()),
        None => Ok(work.await),
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
#[derive(Default)]
struct CancelSystemProxyLookup {
    cancelled: Arc<AtomicBool>,
    worker: Option<tokio::task::AbortHandle>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl Drop for CancelSystemProxyLookup {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            // This prevents a queued blocking job from starting when possible.
            // A running job instead observes the flag and closes its native work.
            worker.abort();
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn native_proxy_decision(url: String) -> SystemProxyDecision {
    match validate_native_proxy_url(&url) {
        Ok(()) => SystemProxyDecision::Proxy { url },
        Err(failure) => SystemProxyDecision::Unavailable { failure },
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn validate_native_proxy_url(url: &str) -> Result<(), RouteFailureClass> {
    let parsed = reqwest::Url::parse(url).map_err(|_| RouteFailureClass::InvalidProxyConfig)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(RouteFailureClass::UnsupportedProxyScheme);
    }
    if parsed.host().is_none() || parsed.port() == Some(0)
        || parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return Err(RouteFailureClass::InvalidProxyConfig);
    }
    Ok(())
}
