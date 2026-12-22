pub use codex_protocol::auth::RefreshTokenFailedError;
pub use codex_protocol::auth::RefreshTokenFailedReason;

use serde::Deserialize;
use serde_json::Value;

/// Parse only an OAuth code, never a provider-supplied diagnostic message.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OAuthErrorCode {
    AccessDenied,
    InvalidClient,
    InvalidGrant,
    InvalidRequest,
    InvalidScope,
    ServerError,
    TemporarilyUnavailable,
    UnauthorizedClient,
    UnsupportedGrantType,
    UnsupportedResponseType,
    RefreshTokenExpired,
    RefreshTokenReused,
    RefreshTokenInvalidated,
    #[serde(other)]
    Other,
}

impl OAuthErrorCode {
    pub(crate) fn parse(code: &str) -> Self {
        let input = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(code);
        Self::deserialize(input).unwrap_or(Self::Other)
    }

    pub(super) fn deterministic_code(self) -> Option<&'static str> {
        match self {
            Self::InvalidClient => Some("invalid_client"),
            Self::InvalidGrant => Some("invalid_grant"),
            Self::InvalidRequest => Some("invalid_request"),
            Self::InvalidScope => Some("invalid_scope"),
            Self::UnauthorizedClient => Some("unauthorized_client"),
            Self::UnsupportedGrantType => Some("unsupported_grant_type"),
            _ => None,
        }
    }

    fn diagnostic_code(self) -> Option<&'static str> {
        match self {
            Self::ServerError => Some("server_error"),
            Self::TemporarilyUnavailable => Some("temporarily_unavailable"),
            _ => self.deterministic_code(),
        }
    }
}

pub(crate) fn oauth_error_category(code: Option<&str>) -> &'static str {
    match code.map(OAuthErrorCode::parse) {
        None => "missing",
        Some(OAuthErrorCode::AccessDenied) => "access_denied",
        Some(OAuthErrorCode::UnsupportedResponseType) => "unsupported_response_type",
        Some(code) => code.diagnostic_code().unwrap_or("other"),
    }
}

pub(crate) fn nested_error_code(json: &Value) -> Option<&str> {
    let error = json.get("error")?;
    error.as_str().or_else(|| error.get("code")?.as_str())
}

// Token endpoints may echo credentials. Only exact nested codes are safe to
// report, even when refresh classification accepts case or envelope variants.
pub(super) fn safe_error_message(json: &Value) -> &'static str {
    nested_error_code(json)
        .map(OAuthErrorCode::parse)
        .and_then(OAuthErrorCode::diagnostic_code)
        .unwrap_or("OAuth endpoint rejected the request (response details withheld)")
}

pub(super) fn try_parse_error_message(text: &str) -> &'static str {
    safe_error_message(&serde_json::from_str(text).unwrap_or_default())
}
