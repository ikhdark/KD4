//! Transport settings for the mandatory route-aware HTTP client.

use http::HeaderMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use crate::BuildCustomCaTransportError;
use crate::BuildRouteAwareHttpClientError;
use crate::ClientRouteClass;
use crate::HttpClientFactory;
use crate::OutboundProxyRoute;
use crate::chatgpt_cloudflare_cookies::ChatGptCookieStore;
use crate::client::RequestLogging;
use crate::client::ResolvedHttpClient;
use crate::custom_ca::CustomCaPolicy;
use crate::custom_ca::validate_reqwest_client_with_custom_ca_policy;
use crate::with_chatgpt_cloudflare_cookie_store;

pub(crate) const MAX_IDLE_CONNECTIONS_PER_ORIGIN: usize = 8;
pub(crate) const MAX_IDLE_ORIGINS_PER_CLIENT: usize = 64;
const MAX_CONNECTING: usize = 32;

pub(crate) static CONNECT_BUDGET: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTING)));

/// Configures the transport used by a [`crate::RouteAwareClientPool`].
#[derive(Clone)]
pub struct HttpClientBuilder {
    default_headers: Option<HeaderMap>,
    follow_redirects: bool,
    disable_protocol_retries: bool,
    connect_timeout: Option<Duration>,
    request_timeout: Option<Option<Duration>>,
    tls_certs_only: Option<Vec<reqwest::Certificate>>,
    identity: Option<reqwest::Identity>,
    https_only: bool,
    chatgpt_cloudflare_cookie_store: bool,
    chatgpt_cookie_store: Option<Arc<ChatGptCookieStore>>,
    request_logging: RequestLogging,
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

    /// Use a single dispatch even for cloneable request bodies.
    pub fn without_protocol_retries(mut self) -> Self {
        self.disable_protocol_retries = true;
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

    /// Suppresses request URL and response-header diagnostics.
    pub fn without_request_logging(mut self) -> Self {
        self.request_logging = RequestLogging::Disabled;
        self
    }

    pub(crate) fn build_for_resolved_route(
        mut self,
        http_client_factory: &HttpClientFactory,
        route_class: ClientRouteClass,
        route: &OutboundProxyRoute,
    ) -> Result<ResolvedHttpClient, BuildRouteAwareHttpClientError> {
        self.chatgpt_cookie_store = http_client_factory.chatgpt_cookie_store();
        // The pool applies defaults to the initial request only. Redirect hops
        // carry only the headers that survived redirect transformations.
        self.default_headers = None;
        let request_logging = self.request_logging;
        let custom_ca_policy = self.custom_ca_policy();
        let builder = self.base_reqwest_builder();
        let inner = http_client_factory.build_reqwest_client_for_resolved_route(
            builder,
            route_class,
            route,
            custom_ca_policy,
        )?;
        Ok(ResolvedHttpClient::from_parts(inner, request_logging))
    }

    /// Validates transport and trust settings without creating a request client.
    pub fn validate_transport_configuration(self) -> Result<(), BuildCustomCaTransportError> {
        let policy = self.custom_ca_policy();
        validate_reqwest_client_with_custom_ca_policy(self.base_reqwest_builder(), policy)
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
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_ORIGIN)
            .pool_max_idle_origins(MAX_IDLE_ORIGINS_PER_CLIENT)
            .connect_budget(Arc::clone(&CONNECT_BUDGET))
            .dns_resolver(Arc::clone(&crate::system_dns::SYSTEM_RESOLVER));
        if self.disable_protocol_retries {
            builder = builder.retry(reqwest::retry::never());
        }
        if let Some(default_headers) = self.default_headers {
            builder = builder.default_headers(default_headers);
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

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self {
            default_headers: None,
            follow_redirects: true,
            disable_protocol_retries: false,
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

