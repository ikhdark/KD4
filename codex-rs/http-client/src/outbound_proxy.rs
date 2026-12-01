//! Conservative outbound proxy selection for resolver-aware HTTP clients.
//!
//! When enabled, platform system discovery is tried first, explicit environment
//! proxies are the fallback, and the final fallback is a direct connection.
//! When disabled, callers retain the existing reqwest builder behavior.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::time::Instant;

use tokio::sync::Notify;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use tokio::sync::Semaphore;

use http::HeaderValue;

use crate::chatgpt_cloudflare_cookies::ChatGptCookieStore;
use crate::custom_ca::BuildCustomCaTransportError;
use crate::custom_ca::CustomCaPolicy;
use crate::custom_ca::build_reqwest_client_with_custom_ca_policy;
use sha2::Digest;
use sha2::Sha256;
use thiserror::Error;

const SYSTEM_PROXY_SUCCESS_CACHE_TTL: Duration = Duration::from_secs(60);
const SYSTEM_PROXY_UNAVAILABLE_CACHE_TTL: Duration = Duration::from_secs(5);
const SYSTEM_PROXY_CACHE_MAX_ENTRIES: usize = 256;
// Bound native jobs from async callers without serializing distinct destinations.
// The key lease below suppresses duplicate lookups across both sync and async callers.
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
            Self::UnsupportedProxyScheme => "unsupported_proxy_scheme",
            Self::ResolverError => "resolver_error",
        })
    }
}

/// Resolved outbound proxy behavior for HTTP clients.
///
/// Callers must choose a policy explicitly so omitting feature resolution cannot silently select
/// legacy behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundProxyPolicy {
    /// Preserve reqwest's built-in proxy behavior.
    ReqwestDefault,
    /// Resolve system/PAC/WPAD settings, then environment settings, then direct routing.
    RespectSystemProxy,
}

/// Resolved proxy route for a concrete outbound destination.
///
/// `TransportDefault` preserves the underlying transport behavior only when system-proxy support
/// is disabled. When system resolution is enabled, environment and direct fallbacks are resolved
/// explicitly so the transport cannot repeat system discovery. Proxy URLs and no-proxy settings
/// are intentionally redacted from `Debug` output because they may contain credentials or private
/// hostnames.
#[derive(Clone, Hash, PartialEq, Eq)]
pub enum OutboundProxyRoute {
    /// Preserve the underlying transport's existing proxy behavior.
    TransportDefault,
    /// Connect directly and bypass transport-level proxy discovery.
    Direct,
    /// Connect through the selected proxy URL.
    Proxy {
        url: String,
        no_proxy: Option<String>,
    },
    /// Try PAC candidates in order, advancing only before application dispatch.
    /// Candidates are flat direct/proxy routes with destination bypass already
    /// resolved; proxy candidates do not carry an additional `no_proxy` policy.
    Fallback { routes: Vec<OutboundProxyRoute> },
}

impl fmt::Debug for OutboundProxyRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TransportDefault => f.write_str("TransportDefault"),
            Self::Direct => f.write_str("Direct"),
            Self::Fallback { routes } => f.debug_struct("Fallback")
                .field("candidate_count", &routes.len()).finish(),
            Self::Proxy { .. } => f
                .debug_struct("Proxy")
                .field("url", &"<redacted>")
                .field("no_proxy", &"<redacted>")
                .finish(),
        }
    }
}

/// Builds route-specific HTTP clients using one resolved outbound proxy policy.
///
/// Construct this once from the effective application configuration and carry it with the
/// session or component that owns outbound requests. Individual request paths should supply only
/// their destination and route class rather than resolving feature state themselves.
#[derive(Clone)]
pub struct HttpClientFactory {
    outbound_proxy_policy: OutboundProxyPolicy,
    chatgpt_cookie_store: Option<Arc<ChatGptCookieStore>>,
}

impl PartialEq for HttpClientFactory {
    fn eq(&self, other: &Self) -> bool {
        self.outbound_proxy_policy == other.outbound_proxy_policy
            && self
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
            .field("outbound_proxy_policy", &self.outbound_proxy_policy)
            .finish()
    }
}

impl HttpClientFactory {
    /// Creates a factory from the outbound proxy policy resolved by the application.
    pub const fn new(outbound_proxy_policy: OutboundProxyPolicy) -> Self {
        Self {
            outbound_proxy_policy,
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

    /// Returns the outbound proxy policy used for clients built by this factory.
    pub const fn outbound_proxy_policy(&self) -> OutboundProxyPolicy {
        self.outbound_proxy_policy
    }

    /// Resolves the proxy route for a concrete destination.
    ///
    /// WebSocket schemes are resolved through their HTTP equivalents so platform PAC and system
    /// proxy APIs apply the same policy to `ws`/`wss` and `http`/`https` destinations. When system
    /// resolution is unavailable, explicit environment settings are resolved before falling back
    /// to a direct route.
    pub fn resolve_proxy_route(&self, request_url: &str) -> OutboundProxyRoute {
        resolve_proxy_route(
            request_url,
            self.outbound_proxy_policy,
        )
    }

    /// Resolves the proxy route for a concrete destination without blocking a Tokio worker.
    pub async fn resolve_proxy_route_async(
        &self,
        request_url: String,
    ) -> io::Result<OutboundProxyRoute> {
        self.resolve_proxy_route_with_deadline(request_url, None)
            .await
            .map(|(route, _)| route)
    }

    /// Resolves a route and returns the exact cache decision used by this request.
    #[doc(hidden)]
    pub async fn resolve_proxy_route_with_deadline(
        &self,
        request_url: String,
        deadline: Option<tokio::time::Instant>,
    ) -> io::Result<(OutboundProxyRoute, ProxyDecisionToken)> {
        check_resolution_deadline(deadline)?;
        if self.outbound_proxy_policy == OutboundProxyPolicy::ReqwestDefault {
            return Ok((OutboundProxyRoute::TransportDefault, ProxyDecisionToken(None)));
        }
        let env_proxy_kind = EnvProxyKind::from_request_url(&request_url);
        let request_url = proxy_resolution_url(&request_url);
        let Some(origin) = RequestOrigin::parse(&request_url) else {
            return Ok((OutboundProxyRoute::Direct, ProxyDecisionToken(None)));
        };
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
        Ok((
            route_from_system_decision(env_proxy_kind, resolved.decision),
            ProxyDecisionToken(Some((key, resolved.generation))),
        ))
    }

    /// Retires a route only if it is still the decision used by the failed attempt.
    #[doc(hidden)]
    pub fn invalidate_cached_proxy_route_if_current(&self, token: ProxyDecisionToken) {
        let Some((key, generation)) = token.0 else {
            return;
        };
        if self.outbound_proxy_policy != OutboundProxyPolicy::RespectSystemProxy {
            return;
        }
        let mut cache = lock_proxy_cache();
        if cache.entries.get(&key).is_some_and(|entry| entry.resolved.generation == generation) {
            cache.entries.remove(&key);
        }
    }

    /// Discard cached OS routing when the caller intentionally invalidates by destination.
    /// Connection failure handling should instead use the decision-scoped method so a stale
    /// attempt cannot retire a newer result.
    pub fn invalidate_cached_proxy_route(&self, request_url: &str) {
        if self.outbound_proxy_policy != OutboundProxyPolicy::RespectSystemProxy {
            return;
        }
        if let Some(cache) = SYSTEM_PROXY_CACHE.get() {
            let key = system_proxy_cache_key(&proxy_resolution_url(request_url));
            let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.remove(&key);
            cache.publishers.remove(&key);
        }
    }

    /// Builds a reqwest client for a concrete outbound route.
    ///
    /// Ordered PAC plans require [`Self::build_client`] or [`crate::RouteAwareClientPool`].
    /// A raw reqwest client cannot implement safe ordered connection fallback.
    pub fn build_reqwest_client(
        &self,
        builder: reqwest::ClientBuilder,
        request_url: &str,
        route_class: ClientRouteClass,
    ) -> Result<reqwest::Client, BuildRouteAwareHttpClientError> {
        build_reqwest_client_for_route(
            builder,
            request_url,
            route_class,
            self.outbound_proxy_policy,
            CustomCaPolicy::HonorProcessEnvironment,
        )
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

fn resolve_proxy_route(
    request_url: &str,
    outbound_proxy_policy: OutboundProxyPolicy,
) -> OutboundProxyRoute {
    if matches!(outbound_proxy_policy, OutboundProxyPolicy::ReqwestDefault) {
        return OutboundProxyRoute::TransportDefault;
    }

    let env_proxy_kind = EnvProxyKind::from_request_url(request_url);
    let request_url = proxy_resolution_url(request_url);
    let Some(origin) = RequestOrigin::parse(&request_url) else {
        return OutboundProxyRoute::Direct;
    };

    route_from_system_decision(
        env_proxy_kind,
        resolve_system_proxy(&request_url, &origin),
    )
}

fn route_from_system_decision(
    env_proxy_kind: EnvProxyKind,
    decision: SystemProxyDecision,
) -> OutboundProxyRoute {
    match decision {
        SystemProxyDecision::Direct => {
            tracing::debug!(system_proxy_decision = "direct", "selected outbound proxy route");
            OutboundProxyRoute::Direct
        }
        SystemProxyDecision::Proxy { url } => OutboundProxyRoute::Proxy {
            url,
            no_proxy: None,
        },
        SystemProxyDecision::Unavailable { failure } => {
            let route = resolve_env_proxy_route(env_proxy_kind);
            let fallback = if matches!(route, OutboundProxyRoute::Direct) { "direct" } else { "environment" };
            tracing::debug!(system_proxy_decision = "unavailable", proxy_resolution_failure = %failure,
                proxy_fallback = fallback, "selected outbound proxy route");
            route
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        SystemProxyDecision::Fallback { routes } => OutboundProxyRoute::Fallback { routes },
    }
}

fn resolve_env_proxy_route(
    env_proxy_kind: EnvProxyKind,
) -> OutboundProxyRoute {
    let proxy_url = match env_proxy_kind {
        EnvProxyKind::Https => {
            proxy_env_value("HTTPS_PROXY").or_else(|| proxy_env_value("ALL_PROXY"))
        }
        EnvProxyKind::SecureWebSocket => proxy_env_value("HTTPS_PROXY")
            .or_else(|| proxy_env_value("HTTP_PROXY"))
            .or_else(|| proxy_env_value("ALL_PROXY")),
        EnvProxyKind::Http => {
            proxy_env_value("HTTP_PROXY").or_else(|| proxy_env_value("ALL_PROXY"))
        }
        EnvProxyKind::Other => proxy_env_value("ALL_PROXY"),
    };
    match proxy_url {
        Some(url) => OutboundProxyRoute::Proxy {
            url,
            no_proxy: proxy_env_value("NO_PROXY"),
        },
        None => OutboundProxyRoute::Direct,
    }
}

/// Environment route for WebSockets, shared by default and system-resolver fallback.
pub fn websocket_environment_proxy_route(request_url: &str) -> OutboundProxyRoute {
    resolve_env_proxy_route(EnvProxyKind::from_request_url(request_url))
}

/// Destination bypass policy shared by HTTP system proxies and WebSockets.
pub fn proxy_bypasses_url(no_proxy: &str, request_url: &str) -> bool {
    RequestOrigin::parse(request_url)
        .is_some_and(|origin| no_proxy_matches_origin(no_proxy, &origin))
}

#[derive(Clone, Copy)]
enum EnvProxyKind {
    Http,
    Https,
    SecureWebSocket,
    Other,
}

impl EnvProxyKind {
    fn from_request_url(request_url: &str) -> Self {
        let scheme = request_url
            .parse::<http::Uri>()
            .ok()
            .and_then(|uri| uri.scheme_str().map(str::to_ascii_lowercase));
        match scheme.as_deref() {
            Some("http" | "ws") => Self::Http,
            Some("https") => Self::Https,
            Some("wss") => Self::SecureWebSocket,
            Some(_) | None => Self::Other,
        }
    }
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
    #[error("Ordered PAC routes require the HTTP client facade, not a raw reqwest client")]
    OrderedProxyRoutesRequireFacade,
}

impl From<BuildRouteAwareHttpClientError> for io::Error {
    fn from(error: BuildRouteAwareHttpClientError) -> Self {
        match error {
            BuildRouteAwareHttpClientError::CustomCa(error) => error.into(),
            BuildRouteAwareHttpClientError::InvalidProxyConfig { .. }
            | BuildRouteAwareHttpClientError::OrderedProxyRoutesRequireFacade => io::Error::other(error),
        }
    }
}

/// Builds a reqwest client with conservative route selection and shared CA handling.
///
/// Unavailable platform resolution falls back to environment proxies and then direct. Errors after
/// a route is selected are returned without trying another route. Ordered PAC candidates require
/// the HTTP facade, which distinguishes pre-dispatch failure from a possibly accepted request.
fn build_reqwest_client_for_route(
    builder: reqwest::ClientBuilder,
    request_url: &str,
    route_class: ClientRouteClass,
    outbound_proxy_policy: OutboundProxyPolicy,
    custom_ca_policy: CustomCaPolicy,
) -> Result<reqwest::Client, BuildRouteAwareHttpClientError> {
    let builder = configure_proxy_for_route(
        builder,
        request_url,
        route_class,
        outbound_proxy_policy,
    )?;
    build_reqwest_client_with_custom_ca_policy(builder, custom_ca_policy).map_err(Into::into)
}

fn configure_proxy_for_route(
    builder: reqwest::ClientBuilder,
    request_url: &str,
    route_class: ClientRouteClass,
    outbound_proxy_policy: OutboundProxyPolicy,
) -> Result<reqwest::ClientBuilder, BuildRouteAwareHttpClientError> {
    let route = resolve_proxy_route(
        request_url,
        outbound_proxy_policy,
    );
    configure_builder_for_resolved_route(builder, route_class, &route)
}

fn configure_builder_for_resolved_route(
    builder: reqwest::ClientBuilder,
    route_class: ClientRouteClass,
    route: &OutboundProxyRoute,
) -> Result<reqwest::ClientBuilder, BuildRouteAwareHttpClientError> {
    match route {
        OutboundProxyRoute::TransportDefault => Ok(builder),
        OutboundProxyRoute::Fallback { .. } => Err(BuildRouteAwareHttpClientError::OrderedProxyRoutesRequireFacade),
        OutboundProxyRoute::Direct => Ok(builder.no_proxy()),
        OutboundProxyRoute::Proxy { url, no_proxy } => {
            configure_concrete_proxy(builder, route_class, url, no_proxy.as_deref())
        }
    }
}

fn configure_concrete_proxy(
    builder: reqwest::ClientBuilder,
    route_class: ClientRouteClass,
    proxy_url: &str,
    no_proxy: Option<&str>,
) -> Result<reqwest::ClientBuilder, BuildRouteAwareHttpClientError> {
    let invalid = |_| BuildRouteAwareHttpClientError::InvalidProxyConfig { route_class };
    let proxy = reqwest::Proxy::all(proxy_url).map_err(invalid)?;
    let proxy = if let Some(no_proxy) = no_proxy {
        let no_proxy = no_proxy.to_owned();
        let proxy_url = proxy_url.to_owned();
        // A fixed client can follow redirects or serve other targets. Keep the snapshot
        // and use our shared WebSocket bypass policy at every destination instead of
        // freezing an initial bypass into a direct-only client.
        reqwest::Proxy::custom(move |destination| {
            (!proxy_bypasses_url(&no_proxy, destination.as_str())).then(|| proxy_url.clone())
        })
    } else {
        proxy
    };
    Ok(builder.no_proxy().proxy(proxy))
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
        let uri = request_url.parse::<http::Uri>().ok()?;
        let scheme = uri.scheme_str()?.to_ascii_lowercase();
        let host = uri.host()?.trim_matches(['[', ']']).to_ascii_lowercase();
        let port = uri.port_u16().or(match scheme.as_str() {
            "http" | "ws" => Some(80),
            "https" | "wss" => Some(443),
            _ => None,
        })?;
        Some(Self { scheme, host, port })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SystemProxyDecision {
    Direct,
    Proxy { url: String },
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    Fallback { routes: Vec<OutboundProxyRoute> },
    Unavailable { failure: RouteFailureClass },
}

/// Opaque identity of a concrete system decision, independent of the route's proxy secrets.
#[derive(Clone, Copy)]
pub struct ProxyDecisionToken(Option<([u8; 32], u64)>);

#[derive(Clone)]
struct ResolvedSystemProxy {
    decision: SystemProxyDecision,
    generation: u64,
}

fn resolve_system_proxy(request_url: &str, origin: &RequestOrigin) -> SystemProxyDecision {
    let key = system_proxy_cache_key(request_url);
    if let Some(resolved) = cached_system_proxy_decision(&key) {
        return resolved.decision;
    }
    let _lease = system_proxy_resolution_gate(key).acquire_sync();
    if let Some(resolved) = cached_system_proxy_decision(&key) {
        return resolved.decision;
    }
    lookup_system_proxy(key, request_url, origin, &|| false)
        .expect("synchronous proxy lookup was not cancelled")
        .decision
}

fn lookup_system_proxy(
    key: [u8; 32],
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<ResolvedSystemProxy> {
    let mut cache = lock_proxy_cache();
    // For async calls this also runs inside the blocking worker, not just before it was
    // queued. An expired request must not begin native discovery on a late worker poll.
    if is_cancelled() {
        return None;
    }
    cache.next_generation = cache.next_generation.wrapping_add(1);
    let generation = cache.next_generation;
    cache.publishers.insert(key, generation);
    drop(cache);

    let publisher = SystemProxyPublisher { key, generation };
    let decision = resolve_platform_system_proxy(request_url, origin, is_cancelled);
    let mut cache = lock_proxy_cache();
    if is_cancelled() {
        return None;
    }
    let resolved = ResolvedSystemProxy { decision, generation };
    if cache.publishers.get(&key) == Some(&generation) {
        insert_system_proxy_cache_entry(&mut cache.entries, key, resolved.clone(), Instant::now());
    }
    drop(cache);
    drop(publisher);
    Some(resolved)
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

#[derive(Default)]
struct ResolutionGate {
    busy: Mutex<bool>,
    sync_ready: Condvar,
    async_ready: Notify,
}

impl ResolutionGate {
    fn acquire_sync(self: Arc<Self>) -> ResolutionLease {
        let mut busy = self.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *busy {
            busy = self.sync_ready.wait(busy).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *busy = true;
        drop(busy);
        ResolutionLease(self)
    }

    async fn acquire_async(self: Arc<Self>) -> ResolutionLease {
        loop {
            // notify_waiters also marks a Notified future created before the state check.
            let ready = self.async_ready.notified();
            let acquired = {
                let mut busy = self.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *busy {
                    false
                } else {
                    *busy = true;
                    true
                }
            };
            if acquired {
                drop(ready);
                return ResolutionLease(self);
            }
            ready.await;
        }
    }
}

struct ResolutionLease(Arc<ResolutionGate>);

impl Drop for ResolutionLease {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.0.sync_ready.notify_one();
        self.0.async_ready.notify_waiters();
    }
}

fn system_proxy_resolution_gate(key: [u8; 32]) -> Arc<ResolutionGate> {
    let mut cache = lock_proxy_cache();
    if let Some(gate) = cache.gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    cache.gates.retain(|_, gate| gate.strong_count() != 0);
    let gate = Arc::new(ResolutionGate::default());
    cache.gates.insert(key, Arc::downgrade(&gate));
    gate
}

struct SystemProxyPublisher {
    key: [u8; 32],
    generation: u64,
}

impl Drop for SystemProxyPublisher {
    fn drop(&mut self) {
        let mut cache = lock_proxy_cache();
        if cache.publishers.get(&self.key) == Some(&self.generation) {
            cache.publishers.remove(&self.key);
        }
    }
}

struct CachedSystemProxyDecision {
    resolved: ResolvedSystemProxy,
    expires_at: Instant,
}

#[derive(Default)]
struct SystemProxyCache {
    entries: HashMap<[u8; 32], CachedSystemProxyDecision>,
    gates: HashMap<[u8; 32], Weak<ResolutionGate>>,
    publishers: HashMap<[u8; 32], u64>,
    next_generation: u64,
}

static SYSTEM_PROXY_CACHE: OnceLock<Mutex<SystemProxyCache>> = OnceLock::new();

fn lock_proxy_cache() -> std::sync::MutexGuard<'static, SystemProxyCache> {
    SYSTEM_PROXY_CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cached_system_proxy_decision(key: &[u8; 32]) -> Option<ResolvedSystemProxy> {
    let mut cache = lock_proxy_cache();
    let cached = cache.entries.get(key)?;
    if cached.expires_at > Instant::now() {
        return Some(cached.resolved.clone());
    }
    cache.entries.remove(key);
    None
}

fn insert_system_proxy_cache_entry(
    cache: &mut HashMap<[u8; 32], CachedSystemProxyDecision>,
    key: [u8; 32],
    resolved: ResolvedSystemProxy,
    now: Instant,
) {
    let ttl = match &resolved.decision {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        SystemProxyDecision::Fallback { .. } => SYSTEM_PROXY_SUCCESS_CACHE_TTL,
        SystemProxyDecision::Direct | SystemProxyDecision::Proxy { .. } => {
            SYSTEM_PROXY_SUCCESS_CACHE_TTL
        }
        SystemProxyDecision::Unavailable { .. } => SYSTEM_PROXY_UNAVAILABLE_CACHE_TTL,
    };

    cache.retain(|_, cached| cached.expires_at > now);
    if cache.len() >= SYSTEM_PROXY_CACHE_MAX_ENTRIES
        && !cache.contains_key(&key)
        && let Some(cache_key_to_evict) = cache
            .iter()
            .min_by_key(|(_, cached)| cached.expires_at)
            .map(|(cache_key, _)| *cache_key)
    {
        cache.remove(&cache_key_to_evict);
    }
    cache.insert(
        key,
        CachedSystemProxyDecision {
            resolved,
            expires_at: now + ttl,
        },
    );
}

fn system_proxy_cache_key(request_url: &str) -> [u8; 32] {
    // Keep URL-specific PAC decisions without retaining the raw routed URL.
    // The cache is process-local: hexadecimal encoding only adds an allocation
    // and doubles the hashed key bytes on every warm lookup.
    let mut hasher = Sha256::new();
    hasher.update(b"system-proxy-cache-v1\0");
    hasher.update(request_url.as_bytes());
    hasher.finalize().into()
}

fn no_proxy_matches_origin(no_proxy: &str, origin: &RequestOrigin) -> bool {
    no_proxy
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| no_proxy_entry_matches_origin(entry, origin))
}

fn no_proxy_entry_matches_origin(entry: &str, origin: &RequestOrigin) -> bool {
    if entry == "*" {
        return true;
    }

    let mut entry = entry
        .strip_prefix("http://")
        .or_else(|| entry.strip_prefix("https://"))
        .unwrap_or(entry)
        .to_ascii_lowercase();
    if let Some((network, prefix)) = entry.rsplit_once('/') {
        let network = network.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
        let address = origin.host.parse::<std::net::IpAddr>();
        let prefix = prefix.parse::<u32>();
        return match (network, address, prefix) {
            (Ok(std::net::IpAddr::V4(network)), Ok(std::net::IpAddr::V4(address)), Ok(bits @ 0..=32)) => {
                let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (Ok(std::net::IpAddr::V6(network)), Ok(std::net::IpAddr::V6(address)), Ok(bits @ 0..=128)) => {
                let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        };
    }
    let mut port = None;
    if let Some(bracketed) = entry.strip_prefix('[') {
        let Some((host, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        if !suffix.is_empty() {
            port = suffix
                .strip_prefix(':')
                .and_then(|port| port.parse::<u16>().ok());
            if port.is_none() {
                return false;
            }
        }
        entry = host.to_string();
    } else if let Some((host, parsed_port)) =
        entry.rsplit_once(':').and_then(|(host, candidate_port)| {
            if host.contains(':') {
                return None;
            }
            candidate_port
                .parse::<u16>()
                .ok()
                .map(|parsed_port| (host.to_string(), parsed_port))
        })
    {
        entry = host;
        port = Some(parsed_port);
    }
    if port.is_some_and(|port| port != origin.port) {
        return false;
    }

    if let Some(suffix) = entry.strip_prefix('.') {
        return origin.host == suffix || origin.host.ends_with(&format!(".{suffix}"));
    }

    if entry.contains('*') {
        return wildcard_host_match(&entry, &origin.host);
    }

    match (origin.host.parse::<std::net::IpAddr>(), entry.parse::<std::net::IpAddr>()) {
        (Ok(address), Ok(rule)) => address == rule,
        (Err(_), Err(_)) => origin.host == entry || origin.host.ends_with(&format!(".{entry}")),
        _ => false,
    }
}

fn wildcard_host_match(pattern: &str, host: &str) -> bool {
    let mut remaining = host;
    let mut first = true;
    let mut parts = pattern.split('*').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        if first && !pattern.starts_with('*') {
            let Some(stripped) = remaining.strip_prefix(part) else {
                return false;
            };
            remaining = stripped;
        } else if parts.peek().is_none() {
            return remaining.ends_with(part);
        } else {
            let Some(index) = remaining.find(part) else {
                return false;
            };
            remaining = &remaining[index + part.len()..];
        }
        first = false;
    }
    pattern.ends_with('*') || remaining.is_empty()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedProxyListDecision {
    Direct,
    Proxy(String),
    UnsupportedScheme,
    Unavailable,
}

#[cfg(target_os = "windows")]
fn parse_static_proxy_list(input: &str, target_scheme: &str) -> ParsedProxyListDecision {
    let mut saw_mapping = false;
    let mut saw_default = false;
    for token in input
        .split(|ch: char| ch == ';' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
    {
        if let Some((key, _)) = token.split_once('=') {
            saw_mapping = true;
            if key.eq_ignore_ascii_case(target_scheme) {
                return parse_proxy_token(token, target_scheme);
            }
        } else {
            saw_default = true;
        }
    }
    if saw_mapping && !saw_default {
        ParsedProxyListDecision::Direct
    } else {
        parse_proxy_list(input, target_scheme)
    }
}

fn parse_proxy_list(input: &str, target_scheme: &str) -> ParsedProxyListDecision {
    let mut saw_unsupported = false;
    for token in proxy_list_tokens(input) {
        match parse_proxy_token(token, target_scheme) {
            decision @ (ParsedProxyListDecision::Direct | ParsedProxyListDecision::Proxy(_)) => return decision,
            ParsedProxyListDecision::UnsupportedScheme => saw_unsupported = true,
            ParsedProxyListDecision::Unavailable => {},
        }
    }
    if saw_unsupported {
        ParsedProxyListDecision::UnsupportedScheme
    } else {
        ParsedProxyListDecision::Unavailable
    }
}

fn proxy_list_tokens(input: &str) -> impl Iterator<Item = &str> {
    input.split(';').map(str::trim).filter(|segment| !segment.is_empty()).flat_map(|segment| {
        let mut parts = segment.split_whitespace();
        let directive = parts.next();
        let hostport = parts.next();
        let extra = parts.next();
        let is_proxy_directive = matches!(
            directive.map(str::to_ascii_lowercase).as_deref(),
            Some("proxy" | "http" | "https" | "socks" | "socks4" | "socks5")
        ) && hostport.is_some() && extra.is_none();
        // Keep a PAC directive and its authority together. Bare WinHTTP proxy
        // lists may instead contain whitespace-separated authorities.
        let directive = is_proxy_directive.then_some(segment);
        let tokens = (!is_proxy_directive).then(|| segment.split_whitespace());
        directive.into_iter().chain(tokens.into_iter().flatten())
    })
}

fn parse_proxy_token(token: &str, target_scheme: &str) -> ParsedProxyListDecision {
    if token.eq_ignore_ascii_case("DIRECT") {
        return ParsedProxyListDecision::Direct;
    }

    if let Some(decision) = parse_proxy_key_token(token, target_scheme) {
        return decision;
    }
    if token.contains('=') {
        return ParsedProxyListDecision::Unavailable;
    }

    let mut parts = token.split_whitespace();
    let directive = parts.next();
    let hostport = parts.next();
    if let (Some(directive), Some(hostport), None) = (directive, hostport, parts.next()) {
        return match directive.to_ascii_lowercase().as_str() {
            "proxy" | "http" => proxy_url_from_hostport("http", hostport),
            "https" => proxy_url_from_hostport("https", hostport),
            "socks" | "socks4" | "socks5" => ParsedProxyListDecision::UnsupportedScheme,
            _ => ParsedProxyListDecision::Unavailable,
        };
    }

    proxy_url_from_hostport("http", token)
}

fn parse_proxy_key_token(token: &str, target_scheme: &str) -> Option<ParsedProxyListDecision> {
    let (key, value) = token.split_once('=')?;
    if key.trim().eq_ignore_ascii_case(target_scheme) {
        Some(proxy_url_from_hostport("http", value.trim()))
    } else {
        Some(ParsedProxyListDecision::Unavailable)
    }
}

fn proxy_url_from_hostport(proxy_scheme: &str, hostport: &str) -> ParsedProxyListDecision {
    if hostport.is_empty() {
        return ParsedProxyListDecision::Unavailable;
    }
    let url = if hostport.contains("://") {
        hostport.to_owned()
    } else {
        format!("{proxy_scheme}://{hostport}")
    };
    match validate_native_proxy_url(&url) {
        Ok(_) => ParsedProxyListDecision::Proxy(url),
        Err(RouteFailureClass::UnsupportedProxyScheme) => ParsedProxyListDecision::UnsupportedScheme,
        Err(_) => ParsedProxyListDecision::Unavailable,
    }
}

fn validate_native_proxy_url(url: &str) -> Result<reqwest::Url, RouteFailureClass> {
    let parsed = reqwest::Url::parse(url).map_err(|_| RouteFailureClass::InvalidProxyConfig)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(RouteFailureClass::UnsupportedProxyScheme);
    }
    if parsed.host().is_none() || parsed.port() == Some(0) {
        return Err(RouteFailureClass::InvalidProxyConfig);
    }
    Ok(parsed)
}

fn proxy_env_value(upper: &str) -> Option<String> {
    let lower = upper.to_ascii_lowercase();
    std::env::var(upper).ok()
        .or_else(|| std::env::var(&lower).ok())
        .filter(|value| !value.is_empty())
}



