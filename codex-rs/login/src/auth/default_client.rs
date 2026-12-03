//! Default Codex HTTP client: shared `User-Agent`, `originator`, optional residency header, and
//! `HttpClient` construction.
//!
//! Use [`crate::default_client`] or [`codex_login::default_client`] from other crates in this
//! workspace.

use codex_http_client::BuildCustomCaTransportError;
use codex_http_client::BuildRouteAwareHttpClientError;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
pub use codex_http_client::RequestBuilder as CodexRequestBuilder;
use codex_http_client::RouteAwareClientPool;
use codex_terminal_detection::user_agent;
use http::HeaderMap;
use http::HeaderValue;
use http::header::USER_AGENT;
use std::future::Future;
use std::future::poll_fn;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::task::Poll;
use std::time::Duration;
use tokio::time::Instant;

use crate::outbound_proxy::AuthRouteConfig;

/// Set this to add a suffix to the User-Agent string.
/// App-server initialization sets the first client's suffix together with its originator.
///
/// It is not ideal that we're using a global singleton for this.
/// This is primarily designed to differentiate MCP clients from each other.
/// Because there can only be one MCP server per process, it should be safe for this to be a global static.
/// However, future users of this should use this with caution as a result.
/// In addition, we want to be confident that this value is used for ALL clients and doing that requires a
/// lot of wiring and it's easy to miss code paths by doing so.
/// See https://github.com/openai/codex/pull/3388/files for an example of what that would look like.
/// Finally, we want to make sure this is set for ALL mcp clients without needing to know a special env var
/// or having to set data that they already specified in the mcp initialize request somewhere else.
///
/// A space is automatically added between the suffix and the rest of the User-Agent string.
/// The full user agent string is returned from the mcp initialize response.
/// Parenthesis will be added by Codex. This should only specify what goes inside of the parenthesis.
pub static USER_AGENT_SUFFIX: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";
pub const CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR: &str = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";
pub const RESIDENCY_HEADER_NAME: &str = "x-openai-internal-codex-residency";

pub use codex_config::ResidencyRequirement;

#[derive(Debug, Clone)]
pub struct Originator {
    pub value: String,
    pub header_value: HeaderValue,
}
// The suffix remains directly mutable by public callers. An initializer that sets both
// values holds the suffix mutex until the originator has been published. Readers of the
// pair snapshot the originator under that same mutex.
static ORIGINATOR: OnceLock<Originator> = OnceLock::new();
static FALLBACK_ORIGINATOR: LazyLock<Originator> = LazyLock::new(|| Originator {
    value: DEFAULT_ORIGINATOR.to_string(),
    header_value: HeaderValue::from_static(DEFAULT_ORIGINATOR),
});
static REQUIREMENTS_RESIDENCY: LazyLock<RwLock<Option<ResidencyRequirement>>> =
    LazyLock::new(|| RwLock::new(None));
static PLATFORM_USER_AGENT: LazyLock<String> = LazyLock::new(|| {
    let os_info = os_info::get();
    format!(
        "{} {}; {}",
        os_info.os_type(),
        os_info.version(),
        os_info.architecture().unwrap_or("unknown")
    )
});
static ROUTE_AWARE_CLIENT_BUILD_PERMIT: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(1);

#[derive(Debug)]
pub enum SetOriginatorError {
    InvalidHeaderValue,
    AlreadyInitialized,
}

fn originator_from_value(value: String) -> Originator {
    match HeaderValue::from_str(&value) {
        Ok(header_value) => Originator {
            value,
            header_value,
        },
        Err(e) => {
            tracing::error!("Unable to turn originator override {value} into header value: {e}");
            FALLBACK_ORIGINATOR.clone()
        }
    }
}

pub fn set_default_originator(value: String) -> Result<(), SetOriginatorError> {
    set_default_client_identity(value, /*user_agent_suffix*/ None)
}

/// Set the first app-server client's identity. An environment-owned originator never
/// inherits a suffix from the initializing client.
pub fn set_default_originator_with_user_agent_suffix(
    value: String,
    user_agent_suffix: String,
) -> Result<(), SetOriginatorError> {
    set_default_client_identity(value, Some(user_agent_suffix))
}

fn set_default_client_identity(
    value: String,
    user_agent_suffix: Option<String>,
) -> Result<(), SetOriginatorError> {
    if HeaderValue::from_str(&value).is_err() {
        return Err(SetOriginatorError::InvalidHeaderValue);
    }
    let override_value = std::env::var_os(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR);
    let user_agent_suffix = user_agent_suffix.filter(|_| override_value.is_none());
    let originator = originator_from_value(
        override_value
            .and_then(|value| value.into_string().ok())
            .unwrap_or(value),
    );

    if let Some(user_agent_suffix) = user_agent_suffix
        && let Ok(mut suffix) = USER_AGENT_SUFFIX.lock()
    {
        let mut published = false;
        ORIGINATOR.get_or_init(|| {
            *suffix = Some(user_agent_suffix);
            published = true;
            originator
        });
        return if published {
            Ok(())
        } else {
            Err(SetOriginatorError::AlreadyInitialized)
        };
    }

    ORIGINATOR
        .set(originator)
        .map_err(|_| SetOriginatorError::AlreadyInitialized)
}

pub fn set_default_client_residency_requirement(enforce_residency: Option<ResidencyRequirement>) {
    let Ok(mut guard) = REQUIREMENTS_RESIDENCY.write() else {
        tracing::warn!("Failed to acquire requirements residency lock");
        return;
    };
    *guard = enforce_residency;
}

pub fn originator() -> Originator {
    current_originator().clone()
}

fn current_originator() -> &'static Originator {
    if let Some(originator) = ORIGINATOR.get() {
        return originator;
    }

    if let Ok(value) = std::env::var(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR) {
        let originator = originator_from_value(value);
        return ORIGINATOR.get_or_init(|| originator);
    }

    &FALLBACK_ORIGINATOR
}

fn client_identity_snapshot() -> (&'static Originator, Option<String>) {
    // Resolve the environment (including any diagnostics) outside the suffix lock.
    let initial_originator = current_originator();
    if let Ok(suffix) = USER_AGENT_SUFFIX.lock() {
        // The first initializer could have published while we waited for the suffix lock.
        return (ORIGINATOR.get().unwrap_or(initial_originator), suffix.clone());
    }

    (initial_originator, None)
}

/// Adds a valid, non-default thread originator override to request headers.
///
/// The default client already supplies the process originator. Thread-scoped callers should use
/// this helper to override that value only when the thread originator differs.
pub fn add_originator_header(headers: &mut HeaderMap, originator_value: &str) {
    let default_originator = originator();
    if originator_value == default_originator.value.as_str() {
        return;
    }

    match HeaderValue::from_str(originator_value) {
        Ok(header_value) => {
            headers.insert("originator", header_value);
        }
        Err(err) => {
            tracing::warn!("ignoring invalid thread originator header value: {err}");
        }
    }
}

pub fn is_first_party_originator(originator_value: &str) -> bool {
    originator_value == DEFAULT_ORIGINATOR
        || originator_value == "codex-tui"
        || originator_value == "codex_vscode"
        || originator_value.starts_with("Codex ")
}

pub fn is_first_party_chat_originator(originator_value: &str) -> bool {
    originator_value == "codex_atlas" || originator_value == "codex_chatgpt_desktop"
}

pub fn get_codex_user_agent() -> String {
    get_codex_user_agent_with_version(env!("CARGO_PKG_VERSION"))
}

/// Format a transport-specific version without changing the default client identity.
pub fn get_codex_user_agent_with_version(build_version: &str) -> String {
    let (originator, suffix) = client_identity_snapshot();
    format_user_agent(build_version, originator, suffix.as_deref())
}

fn format_user_agent(build_version: &str, originator: &Originator, suffix: Option<&str>) -> String {
    let prefix = format!(
        "{}/{build_version} ({}) {}",
        originator.value.as_str(),
        platform_user_agent(),
        user_agent()
    );
    let suffix = suffix
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(String::new, |value| format!(" ({value})"));

    let candidate = format!("{prefix}{suffix}");
    sanitize_user_agent(candidate, &prefix, originator.value.as_str())
}

fn platform_user_agent() -> &'static str {
    PLATFORM_USER_AGENT.as_str()
}

/// Sanitize the user agent string.
///
/// Invalid characters are replaced with an underscore.
///
/// If the user agent fails to parse, it falls back to the base and then to the snapshot's originator.
fn sanitize_user_agent(candidate: String, fallback: &str, originator: &str) -> String {
    if HeaderValue::from_str(candidate.as_str()).is_ok() {
        return candidate;
    }

    let sanitized: String = candidate
        .chars()
        .map(|ch| if matches!(ch, ' '..='~') { ch } else { '_' })
        .collect();
    if !sanitized.is_empty() && HeaderValue::from_str(sanitized.as_str()).is_ok() {
        tracing::warn!(
            "Sanitized Codex user agent because provided suffix contained invalid header characters"
        );
        sanitized
    } else if HeaderValue::from_str(fallback).is_ok() {
        tracing::warn!(
            "Falling back to base Codex user agent because provided suffix could not be sanitized"
        );
        fallback.to_string()
    } else {
        tracing::warn!(
            "Falling back to default Codex originator because base user agent string is invalid"
        );
        originator.to_string()
    }
}

/// Create an HTTP client with default `originator` and `User-Agent` headers set.
///
/// This supported default path preserves the transport's existing proxy behavior and does not opt into
/// Codex's route-aware system/PAC resolution.
pub fn create_client() -> Result<HttpClient, BuildCustomCaTransportError> {
    build_default_client(default_http_client_builder())
}

/// Retains the default client's configuration error behavior for auth
/// constructors that do not need a request client.
pub(crate) fn validate_default_client_configuration() -> Result<(), BuildCustomCaTransportError> {
    default_http_client_builder().validate_default_transport_configuration(is_sandboxed())
}

/// Creates the default client with configured ChatGPT cookies and no sensitive-response logging.
pub fn create_client_with_chatgpt_cookies(
    http_client_factory: &HttpClientFactory,
) -> Result<HttpClient, BuildCustomCaTransportError> {
    build_default_client(
        default_http_client_builder()
            .with_chatgpt_cookies(http_client_factory)
            .without_request_logging(),
    )
}

/// Create the default HTTP client without request URL or response-header diagnostics.
///
/// This preserves the default client's transport proxy behavior while avoiding diagnostics that
/// could expose credentials embedded in request URLs or headers.
pub fn create_client_without_request_logging() -> Result<HttpClient, BuildCustomCaTransportError> {
    build_default_client(default_http_client_builder().without_request_logging())
}

/// Creates a reusable route-aware pool with the default Codex headers and ChatGPT cookie store.
pub fn create_client_pool(
    http_client_factory: HttpClientFactory,
    route_class: ClientRouteClass,
) -> RouteAwareClientPool {
    create_client_pool_with_headers(http_client_factory, route_class, default_headers())
}

/// Builds from the same header snapshot a caller uses to identify its cached pool.
pub fn create_client_pool_with_headers(
    http_client_factory: HttpClientFactory,
    route_class: ClientRouteClass,
    headers: HeaderMap,
) -> RouteAwareClientPool {
    RouteAwareClientPool::with_builder(
        http_client_factory,
        route_class,
        HttpClientBuilder::new()
            .default_headers(headers)
            .with_chatgpt_cloudflare_cookie_store(),
    )
}

/// Creates the default reusable route-aware pool without request diagnostics.
pub fn create_client_pool_without_request_logging(
    http_client_factory: HttpClientFactory,
    route_class: ClientRouteClass,
) -> RouteAwareClientPool {
    RouteAwareClientPool::with_builder(
        http_client_factory,
        route_class,
        default_http_client_builder().without_request_logging(),
    )
}

/// Builds the default Codex HTTP client for a concrete outbound route.
///
/// When route-aware proxy handling is disabled, or the client is running inside the Codex
/// sandbox, this preserves the default client's existing proxy behavior. Otherwise it resolves
/// the destination through the shared system/PAC-aware routing policy.
pub fn create_client_for_route(
    http_client_factory: &HttpClientFactory,
    request_url: &str,
    route_class: ClientRouteClass,
) -> Result<HttpClient, BuildRouteAwareHttpClientError> {
    if matches!(
        http_client_factory.outbound_proxy_policy(),
        OutboundProxyPolicy::ReqwestDefault
    ) || is_sandboxed()
    {
        return create_client().map_err(Into::into);
    }
    default_http_client_builder().build_respecting_outbound_proxy_policy(
        http_client_factory,
        request_url,
        route_class,
    )
}

/// Builds the default Codex HTTP client for a concrete outbound route without blocking the
/// async runtime worker that initiated the request.
pub async fn create_client_for_route_async(
    http_client_factory: HttpClientFactory,
    request_url: String,
    route_class: ClientRouteClass,
) -> std::io::Result<HttpClient> {
    let serialize_build = matches!(
        http_client_factory.outbound_proxy_policy(),
        OutboundProxyPolicy::RespectSystemProxy
    ) && !is_sandboxed();
    let permit = if serialize_build {
        Some(
            ROUTE_AWARE_CLIENT_BUILD_PERMIT
                .acquire()
                .await
                .map_err(std::io::Error::other)?,
        )
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        create_client_for_route(&http_client_factory, &request_url, route_class)
            .map_err(std::io::Error::from)
    })
    .await
    .map_err(std::io::Error::other)?
}

fn default_http_client_builder() -> HttpClientBuilder {
    HttpClientBuilder::new()
        .default_headers(default_headers())
        .with_chatgpt_cloudflare_cookie_store()
}

fn build_default_client(
    builder: HttpClientBuilder,
) -> Result<HttpClient, BuildCustomCaTransportError> {
    if is_sandboxed() {
        builder.build_direct()
    } else {
        builder.build_with_transport_default_proxy()
    }
}

/// Builds an HTTP client for an auth endpoint without Codex default headers.
pub(crate) fn create_raw_auth_client_pool(
    auth_route_config: &AuthRouteConfig,
) -> RouteAwareClientPool {
    RouteAwareClientPool::with_builder(
        auth_route_config.http_client_factory().clone(),
        ClientRouteClass::Auth,
        HttpClientBuilder::new().without_request_logging(),
    )
}

pub(crate) fn create_default_auth_client_pool(
    auth_route_config: &AuthRouteConfig,
) -> RouteAwareClientPool {
    let pool = RouteAwareClientPool::with_builder(
        auth_route_config.http_client_factory().clone(),
        ClientRouteClass::Auth,
        default_http_client_builder().without_request_logging(),
    );
    if is_sandboxed() {
        pool.with_direct_routing()
    } else {
        pool
    }
}

/// Builds a fixed client for an auth endpoint. Redirects are deliberately not followed;
/// multi-request auth flows must use the route-aware pools above.
pub(crate) async fn create_raw_auth_client(
    endpoint: &str,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<HttpClient> {
    let factory = auth_route_config.http_client_factory().clone();
    let endpoint = endpoint.to_owned();
    tokio::task::spawn_blocking(move || {
        HttpClientBuilder::new()
            .without_request_logging()
            .without_redirects()
            .build_respecting_outbound_proxy_policy(&factory, &endpoint, ClientRouteClass::Auth)
            .map_err(std::io::Error::from)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Builds a fixed, no-redirect Codex client for an auth endpoint.
pub(crate) async fn create_default_auth_client(
    endpoint: &str,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<HttpClient> {
    let factory = auth_route_config.http_client_factory();
    let resolve_system_proxy = factory.outbound_proxy_policy()
        == OutboundProxyPolicy::RespectSystemProxy
        && !is_sandboxed();
    if resolve_system_proxy
        && url::Url::parse(endpoint).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
        })
    {
        // Use the shared resolver and its warm cache without occupying the process-wide
        // client-build permit. Keep this pool local so new auth operations still see changed
        // process CA files and a detached TLS build cannot block another client build.
        return create_default_auth_client_pool(auth_route_config)
            .client_for_url(endpoint)
            .await
            .map_err(std::io::Error::other);
    }

    let factory = factory.clone();
    let endpoint = endpoint.to_owned();
    tokio::task::spawn_blocking(move || {
        let builder = default_http_client_builder()
            .without_request_logging()
            .without_redirects();
        if resolve_system_proxy {
            // Retain the concrete builder's URL handling for endpoint overrides rejected
            // by the pool's URL validator.
            builder
                .build_respecting_outbound_proxy_policy(&factory, &endpoint, ClientRouteClass::Auth)
                .map_err(std::io::Error::from)
        } else {
            build_default_client(builder).map_err(std::io::Error::other)
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// One budget for a fixed auth call, including client preparation and response body I/O.
pub(crate) struct AuthRequestDeadline(Instant);

impl AuthRequestDeadline {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self(Instant::now() + timeout)
    }

    pub(crate) fn remaining(&self) -> std::io::Result<Duration> {
        self.0
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(Self::timed_out)
    }

    pub(crate) async fn run<T>(&self, operation: impl Future<Output = T>) -> std::io::Result<T> {
        let mut operation = std::pin::pin!(operation);
        let enforce_deadline = poll_fn(|cx| {
            // The timer can poll a ready inner future first. Do not start or resume I/O
            // once the budget is spent.
            if Instant::now() >= self.0 {
                return Poll::Ready(Err(Self::timed_out()));
            }
            operation.as_mut().poll(cx).map(Ok)
        });
        tokio::time::timeout_at(self.0, enforce_deadline)
            .await
            .map_err(|_| Self::timed_out())?
    }

    fn timed_out() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "auth HTTP request timed out")
    }
}

pub fn default_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    let (originator, suffix) = client_identity_snapshot();
    headers.insert("originator", originator.header_value.clone());
    let user_agent = format_user_agent(env!("CARGO_PKG_VERSION"), originator, suffix.as_deref());
    if let Ok(user_agent) = HeaderValue::from_str(&user_agent) {
        headers.insert(USER_AGENT, user_agent);
    }
    if let Ok(guard) = REQUIREMENTS_RESIDENCY.read()
        && let Some(requirement) = guard.as_ref()
        && !headers.contains_key(RESIDENCY_HEADER_NAME)
    {
        let value = match requirement {
            ResidencyRequirement::Us => HeaderValue::from_static("us"),
        };
        headers.insert(RESIDENCY_HEADER_NAME, value);
    }
    headers
}

fn is_sandboxed() -> bool {
    std::env::var("CODEX_SANDBOX").as_deref() == Ok("seatbelt")
}

