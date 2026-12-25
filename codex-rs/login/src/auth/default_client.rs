//! Default Codex HTTP client: shared `User-Agent`, `originator`, optional residency header, and
//! `HttpClient` construction.
//!
//! Use [`crate::default_client`] or [`codex_login::default_client`] from other crates in this
//! workspace.

mod client_identity;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use http::HeaderMap;
use http::HeaderValue;
use http::header::USER_AGENT;
use std::sync::LazyLock;
use std::sync::RwLock;

use crate::outbound_proxy::AuthRouteConfig;

pub const RESIDENCY_HEADER_NAME: &str = "x-openai-internal-codex-residency";

pub use codex_config::ResidencyRequirement;
pub use client_identity::CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR;
pub use client_identity::DEFAULT_ORIGINATOR;
pub use client_identity::Originator;
pub use client_identity::SetOriginatorError;
pub use client_identity::USER_AGENT_SUFFIX;
pub use client_identity::get_codex_user_agent;
pub use client_identity::get_codex_user_agent_with_version;
pub use client_identity::originator;
pub use client_identity::set_default_originator;
pub use client_identity::set_default_originator_with_user_agent_suffix;
use client_identity::client_identity_snapshot;
use client_identity::format_user_agent;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

static REQUIREMENTS_RESIDENCY: LazyLock<RwLock<Option<ResidencyRequirement>>> =
    LazyLock::new(|| RwLock::new(None));

pub fn set_default_client_residency_requirement(enforce_residency: Option<ResidencyRequirement>) {
    let Ok(mut guard) = REQUIREMENTS_RESIDENCY.write() else {
        tracing::warn!("Failed to acquire requirements residency lock");
        return;
    };
    *guard = enforce_residency;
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

fn default_http_client_builder() -> HttpClientBuilder {
    HttpClientBuilder::new()
        .default_headers(default_headers())
        .with_chatgpt_cloudflare_cookie_store()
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
    RouteAwareClientPool::with_builder(
        auth_route_config.http_client_factory().clone(),
        ClientRouteClass::Auth,
        default_http_client_builder().without_request_logging(),
    )
}

/// Prepares a no-redirect pool for an auth endpoint. Keep it local so each operation
/// observes the current CA configuration without serializing TLS builds.
pub(crate) async fn create_default_auth_client(
    endpoint: &str,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<RouteAwareClientPool> {
    RouteAwareClientPool::with_builder(
        auth_route_config.http_client_factory().clone(),
        ClientRouteClass::Auth,
        default_http_client_builder()
            .without_request_logging()
            .without_redirects(),
    )
    .client_for_url(endpoint)
    .await
    .map_err(|error| std::io::Error::other(error.without_url()))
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
