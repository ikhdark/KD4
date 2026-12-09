use codex_http_client::HttpClientFactory;

/// Carries the application HTTP factory into auth operations. Endpoint resolution and
/// platform details stay in the HTTP client layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRouteConfig {
    http_client_factory: HttpClientFactory,
}

impl AuthRouteConfig {
    /// Shares the application's HTTP factory with auth requests.
    pub fn from_http_client_factory(http_client_factory: HttpClientFactory) -> Self {
        Self {
            http_client_factory,
        }
    }

    /// Returns the HTTP client factory represented by this routing configuration.
    pub fn http_client_factory(&self) -> &HttpClientFactory {
        &self.http_client_factory
    }
}
