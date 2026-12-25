//! Owns the errors of the remote plugin service, including how they are reported.

use std::path::PathBuf;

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

    #[error("failed to read auth token for remote plugin catalog: {0}")]
    AuthToken(#[source] std::io::Error),

    #[error("failed to send remote plugin catalog request to {url}: {source}")]
    Request {
        url: String,
        #[source]
        source: RouteAwareRequestError,
    },

    #[error("workspace plugin upload request failed: {category}")]
    SignedUploadRequest { category: &'static str },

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

    #[error("remote marketplace `{marketplace_name}` is not supported")]
    UnknownMarketplace { marketplace_name: String },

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

    #[error("{}", crate::plugin_bundle_archive::invalid_plugin_path(.path, .reason))]
    InvalidPluginPath { path: PathBuf, reason: String },

    #[error("remote plugin `{remote_plugin_id}` is not available for plugin/share/checkout")]
    PluginShareCheckoutNotAvailable { remote_plugin_id: String },

    #[error("failed to archive plugin at `{path}`: {source}")]
    Archive {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to join plugin archive task: {0}")]
    ArchiveJoin(#[source] tokio::task::JoinError),

    #[error(
        "plugin archive would be {bytes} bytes, exceeding the maximum upload size of {max_bytes} bytes"
    )]
    ArchiveTooLarge { bytes: usize, max_bytes: usize },

    #[error("workspace plugin upload response did not include an etag")]
    MissingUploadEtag,

    #[error("remote plugin listing exceeded {MAX_REMOTE_PLUGIN_LIST_BYTES} total response bytes")]
    ListingTooLarge,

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
            Self::AuthToken(_) => "remote_catalog_auth_token",
            Self::Request { .. } | Self::SignedUploadRequest { .. } => "remote_catalog_request",
            Self::Body { .. } => "remote_catalog_body",
            Self::InventoryTimeout | Self::ListingTimeout { .. } => "remote_catalog_timeout",
            Self::UnexpectedStatus { .. } => "remote_catalog_unexpected_status",
            Self::Decode { .. } => "remote_catalog_decode",
            Self::InvalidBaseUrl(_) => "remote_catalog_invalid_base_url",
            Self::InvalidBaseUrlPath => "remote_catalog_invalid_base_url_path",
            Self::InvalidRequestPathSegment { .. } => "remote_catalog_invalid_request_path_segment",
            Self::UnknownMarketplace { .. } => "remote_catalog_unknown_marketplace",
            Self::UnexpectedPluginId { .. } => "remote_catalog_unexpected_plugin_id",
            Self::UnexpectedEnabledState { .. } => "remote_catalog_unexpected_enabled_state",
            Self::InvalidPluginPath { .. } => "remote_catalog_invalid_plugin_path",
            Self::PluginShareCheckoutNotAvailable { .. } => {
                "remote_catalog_plugin_share_checkout_not_available"
            }
            Self::Archive { .. } => "remote_catalog_archive",
            Self::ArchiveJoin(_) => "remote_catalog_archive_join",
            Self::ArchiveTooLarge { .. } => "remote_catalog_archive_too_large",
            Self::MissingUploadEtag => "remote_catalog_missing_upload_etag",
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
            | Self::SignedUploadRequest { .. }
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
            Self::InvalidPluginPath { .. }
            | Self::InvalidRequestPathSegment { .. }
            | Self::ArchiveTooLarge { .. }
            | Self::UnknownMarketplace { .. } => PluginRemoteErrorReason::InvalidRequest,
            Self::PluginShareCheckoutNotAvailable { .. } => PluginRemoteErrorReason::NotFound,
            Self::Decode { .. }
            | Self::UnexpectedStatus { .. }
            | Self::UnexpectedPluginId { .. }
            | Self::UnexpectedEnabledState { .. }
            | Self::MissingUploadEtag
            | Self::ListingTooLarge
            | Self::UnexpectedResponse(_) => PluginRemoteErrorReason::InvalidResponse,
            Self::HttpClient(_)
            | Self::AuthToken(_)
            | Self::InvalidBaseUrl(_)
            | Self::InvalidBaseUrlPath
            | Self::Archive { .. }
            | Self::ArchiveJoin(_)
            | Self::CacheRemove(_) => PluginRemoteErrorReason::Internal,
        };
        PluginRemoteErrorData {
            reason,
            retryable: reason == PluginRemoteErrorReason::Transient,
        }
    }
}
