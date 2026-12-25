//! Owns the failure categories of a route-aware request.

use std::io;

use http::StatusCode;

use crate::BuildRouteAwareHttpClientError;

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
    pub(crate) fn from_proxy_resolution(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::TimedOut {
            Self::Timeout
        } else {
            RouteAwareClientPoolError::Resolve(error).into()
        }
    }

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

    pub fn is_builder(&self) -> bool {
        matches!(self, Self::Build(_)) || matches!(self, Self::Request(error) if error.is_builder())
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
