//! Owns the errors of the remote plugin service, including how they are reported.

use codex_app_server_protocol_types::PluginRemoteErrorData;
use codex_app_server_protocol_types::PluginRemoteErrorReason;
use codex_http_client::RouteAwareRequestError;

use super::MAX_REMOTE_PLUGIN_LIST_BYTES;

#[derive(Debug, thiserror::Error)]
pub enum RemotePluginCatalogError {
    #[error("failed to build remote plugin catalog HTTP client: {0}")]
    HttpClient(#[from] codex_login::BuildLoginHttpClientError),

    #[error("chatgpt authentication required for remote plugin catalog")]
    AuthRequired,

    #[error("failed to send remote plugin catalog request to {url}: {source}")]
    Request {
        url: String,
        #[source]
        source: RouteAwareRequestError,
    },

    #[error("failed to read remote plugin catalog response from {url}: {source}")]
    Body {
        url: String,
        #[source]
        source: codex_http_client::HttpError,
    },

    #[error("remote installed plugin inventory timed out")]
    InventoryTimeout,

    #[error("{listing} timed out")]
    ListingTimeout { listing: &'static str },

    #[error("remote plugin catalog request to {url} failed with status {status}: {body}")]
    UnexpectedStatus {
        url: String,
        status: http::StatusCode,
        body: String,
    },

    #[error("failed to parse remote plugin catalog response from {url}: {source}")]
    Decode {
        url: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("invalid remote plugin catalog base URL: {0}")]
    InvalidBaseUrl(#[source] url::ParseError),

    #[error("invalid remote plugin catalog base URL path")]
    InvalidBaseUrlPath,

    #[error("remote plugin request path segment `{segment}` is not supported")]
    InvalidRequestPathSegment { segment: String },

    #[error(
        "remote plugin mutation returned unexpected plugin id: expected `{expected}`, got `{actual}`"
    )]
    UnexpectedPluginId { expected: String, actual: String },


    #[error(
        "remote plugin mutation returned unexpected enabled state for `{plugin_id}`: expected {expected_enabled}, got {actual_enabled}"
    )]
    UnexpectedEnabledState {
        plugin_id: String,
        expected_enabled: bool,
        actual_enabled: bool,
    },

    #[error("remote plugin listing exceeded {MAX_REMOTE_PLUGIN_LIST_BYTES} total response bytes")]
    ListingTooLarge,

    /// The official remote catalog is larger than a listing may read.
    #[error("the official remote plugin catalog is too large to list; open the plugin from its own page or link")]
    CatalogNotListed,

    #[error("{0}")]
    UnexpectedResponse(String),

    #[error("{0}")]
    CacheRemove(String),
}

impl RemotePluginCatalogError {
    pub fn telemetry_type(&self) -> &'static str {
        match self {
            Self::HttpClient(_) => "remote_catalog_http_client",
            Self::AuthRequired => "remote_catalog_auth_required",
            Self::Request { .. } => "remote_catalog_request",
            Self::Body { .. } => "remote_catalog_body",
            Self::InventoryTimeout | Self::ListingTimeout { .. } => "remote_catalog_timeout",
            Self::UnexpectedStatus { .. } => "remote_catalog_unexpected_status",
            Self::Decode { .. } => "remote_catalog_decode",
            Self::InvalidBaseUrl(_) => "remote_catalog_invalid_base_url",
            Self::InvalidBaseUrlPath => "remote_catalog_invalid_base_url_path",
            Self::InvalidRequestPathSegment { .. } => "remote_catalog_invalid_request_path_segment",
            Self::UnexpectedPluginId { .. } => "remote_catalog_unexpected_plugin_id",
            Self::UnexpectedEnabledState { .. } => "remote_catalog_unexpected_enabled_state",
            Self::CatalogNotListed => "remote_catalog_not_listed",
            Self::ListingTooLarge | Self::UnexpectedResponse(_) => "remote_catalog_unexpected_response",
            Self::CacheRemove(_) => "remote_catalog_cache_remove",
        }
    }

    pub fn error_data(&self) -> PluginRemoteErrorData {
        let reason = match self {
            Self::AuthRequired => PluginRemoteErrorReason::AuthenticationRequired,
            Self::UnexpectedStatus { status, .. } if *status == http::StatusCode::UNAUTHORIZED => {
                PluginRemoteErrorReason::AuthenticationRequired
            }
            Self::UnexpectedStatus { status, .. } if *status == http::StatusCode::FORBIDDEN => {
                PluginRemoteErrorReason::AccessDenied
            }
            Self::UnexpectedStatus { status, .. } if *status == http::StatusCode::NOT_FOUND => {
                PluginRemoteErrorReason::NotFound
            }
            Self::Request { .. }
            | Self::Body { .. }
            | Self::InventoryTimeout
            | Self::ListingTimeout { .. } => PluginRemoteErrorReason::Transient,
            Self::UnexpectedStatus { status, .. }
                if *status == http::StatusCode::REQUEST_TIMEOUT
                    || *status == http::StatusCode::TOO_MANY_REQUESTS
                    || status.is_server_error() =>
            {
                PluginRemoteErrorReason::Transient
            }
            Self::InvalidRequestPathSegment { .. } | Self::CatalogNotListed => {
                PluginRemoteErrorReason::InvalidRequest
            }
            Self::Decode { .. }
            | Self::UnexpectedStatus { .. }
            | Self::UnexpectedPluginId { .. }
            | Self::UnexpectedEnabledState { .. }
            | Self::ListingTooLarge
            | Self::UnexpectedResponse(_) => PluginRemoteErrorReason::InvalidResponse,
            Self::HttpClient(_)
            | Self::InvalidBaseUrl(_)
            | Self::InvalidBaseUrlPath
            | Self::CacheRemove(_) => PluginRemoteErrorReason::Internal,
        };
        PluginRemoteErrorData {
            reason,
            retryable: reason == PluginRemoteErrorReason::Transient,
        }
    }
}
