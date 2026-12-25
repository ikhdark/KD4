//! Owns what a failed backend request reveals to its caller.

use std::fmt;

use http::StatusCode;

pub enum RequestError {
    LocalAuth(anyhow::Error),
    InvalidResponse(anyhow::Error),
    /// Headers arrived, but the response did not complete. The request may have taken effect.
    IncompleteResponse {
        method: String,
        status: StatusCode,
        source: codex_http_client::HttpError,
    },
    UnexpectedStatus {
        method: String,
        /// Diagnostic URL with userinfo, query and fragment removed for client-produced errors.
        url: String,
        status: StatusCode,
        content_type: String,
        /// Bounded response body for callers that explicitly inspect it. Do not log it.
        body: String,
        retry_after: Option<codex_http_client::RetryAfter>,
        /// The backend refused the credential, in either spelling it uses.
        credential_rejected: bool,
    },
    Other(anyhow::Error),
}

impl RequestError {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::UnexpectedStatus { status, .. } | Self::IncompleteResponse { status, .. } => {
                Some(*status)
            }
            Self::Other(_) | Self::LocalAuth(_) | Self::InvalidResponse(_) => None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::UnexpectedStatus { credential_rejected: true, .. })
    }

    pub fn retry_after(&self) -> Option<codex_http_client::RetryAfter> {
        match self {
            Self::UnexpectedStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

impl fmt::Debug for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalAuth(err) => f.debug_tuple("LocalAuth").field(err).finish(),
            Self::InvalidResponse(err) => f.debug_tuple("InvalidResponse").field(err).finish(),
            Self::Other(err) => f.debug_tuple("Other").field(err).finish(),
            Self::IncompleteResponse {
                method,
                status,
                source,
            } => f
                .debug_struct("IncompleteResponse")
                .field("method", method)
                .field("status", status)
                .field("source", source)
                .finish(),
            Self::UnexpectedStatus {
                method,
                url,
                status,
                content_type,
                body,
                retry_after,
                credential_rejected,
            } => f
                .debug_struct("UnexpectedStatus")
                .field("method", method)
                .field("url", &diagnostic_url(url))
                .field("status", status)
                .field("content_type", content_type)
                .field("body_bytes", &body.len())
                .field("retry_after", retry_after)
                .field("credential_rejected", credential_rejected)
                .finish(),
        }
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteResponse { method, status, .. } => write!(
                f,
                "{method} request dispatched; response incomplete after HTTP {status}"
            ),
            Self::UnexpectedStatus {
                method,
                url,
                status,
                content_type,
                body,
                ..
            } => write!(
                f,
                "{method} {} failed: {status}; content-type={content_type}; diagnostic_body_bytes={}",
                diagnostic_url(url),
                body.len()
            ),
            Self::Other(err) | Self::LocalAuth(err) | Self::InvalidResponse(err) => {
                write!(f, "{err}")
            }
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::IncompleteResponse { source, .. } => Some(source),
            Self::UnexpectedStatus { .. } => None,
            Self::Other(err) | Self::LocalAuth(err) | Self::InvalidResponse(err) => {
                Some(err.as_ref())
            }
        }
    }
}

impl From<anyhow::Error> for RequestError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

/// Retain only the HTTP(S) origin and path. Never format the input on a parse failure.
pub(super) fn diagnostic_url(input: &str) -> String {
    match url::Url::parse(input) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            format!("{}{}", url.origin().ascii_serialization(), url.path())
        }
        _ => "<invalid HTTP URL>".to_owned(),
    }
}
