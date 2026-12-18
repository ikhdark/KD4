//! OAuth refresh endpoint protocol. The manager owns serialization, rotation
//! persistence, retry timing and publication of the validated result.

use chrono::Utc;
use codex_protocol::auth::RefreshTokenFailedError;
use codex_protocol::auth::RefreshTokenFailedReason;
use http::StatusCode;
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

use super::CLIENT_ID;
use super::storage::OAuthContext;
use super::error::try_parse_error_message;
use crate::auth_body::BoundedAuthBodyError;
use crate::auth_body::OAUTH_ERROR_BODY_LIMIT;
use crate::auth_body::OAUTH_TOKEN_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::outbound_proxy::AuthRouteConfig;
use crate::token_data::IdTokenInfo;
use crate::token_data::access_token_expiration;
use crate::token_data::parse_chatgpt_jwt_claims;

const REFRESH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR: &str = "CODEX_REFRESH_TOKEN_URL_OVERRIDE";

const REFRESH_TOKEN_EXPIRED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.";
const REFRESH_TOKEN_REUSED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.";
const REFRESH_TOKEN_INVALIDATED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.";
pub(super) const REFRESH_TOKEN_UNKNOWN_MESSAGE: &str =
    "Your access token could not be refreshed. Please log out and sign in again.";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct OAuthRefreshAuthority {
    endpoint: String,
    client_id: String,
}

impl OAuthRefreshAuthority {
    pub(super) fn from_context(context: Option<&OAuthContext>) -> std::io::Result<Self> {
        Ok(match context {
            Some(context) => Self {
                endpoint: context.endpoint("/oauth/token")?,
                client_id: context.client_id.clone(),
            },
            None => Self {
                endpoint: refresh_token_endpoint(),
                client_id: CLIENT_ID.to_string(),
            },
        })
    }
}

pub(super) enum OAuthRefreshRequestError {
    Transient(std::io::Error),
    Rejected {
        failure: RefreshTokenFailedError,
        predecessor_may_have_rotated: bool,
    },
}

impl From<std::io::Error> for OAuthRefreshRequestError {
    fn from(error: std::io::Error) -> Self {
        Self::Transient(error)
    }
}

// The caller persists the validated response, including independently valid
// refresh-token rotation material from incomplete responses.
pub(super) async fn request_chatgpt_token_refresh(
    refresh_token: String,
    auth_route_config: &AuthRouteConfig,
    authority: &OAuthRefreshAuthority,
    timeout: Duration,
) -> Result<RefreshResponse, OAuthRefreshRequestError> {
    let client = crate::default_client::create_default_auth_client_pool(auth_route_config);
    let refresh_request = RefreshRequest {
        client_id: authority.client_id.clone(),
        grant_type: "refresh_token",
        refresh_token,
    };

    let response = client
        .post(authority.endpoint.as_str())
        // Bound route resolution, headers and the entire response body. Do not
        // wrap persistence: a received rotating token must still be committed.
        .timeout(timeout)
        .header("Content-Type", "application/json")
        .json(&refresh_request)
        .send()
        .await
        .map_err(std::io::Error::other)?;

    let status = response.status();
    if status.is_success() {
        let response =
            bounded_auth_response(response, "OAuth token refresh", OAUTH_TOKEN_BODY_LIMIT)
                .await
                .map_err(std::io::Error::other)?;
        let value = response.json::<Value>().await.map_err(std::io::Error::other)?;
        return RefreshResponse::from_json(value).map_err(Into::into);
    }
    // Do not classify a permanent rejection or token rotation from a partial
    // body. Keep status-based classification and safe diagnostics.
    let (body, oversized) =
        match bounded_auth_response(response, "OAuth refresh error", OAUTH_ERROR_BODY_LIMIT).await {
            Ok(response) => (response.text().await.unwrap_or_default(), false),
            Err(BoundedAuthBodyError::TooLarge { .. }) => (String::new(), true),
            Err(BoundedAuthBodyError::Read(_)) => (String::new(), false),
        };
    tracing::error!(target: "codex_login::auth::manager", "Failed to refresh token: {status}");
    let code = extract_refresh_token_error_code(&body).map(|code| code.to_ascii_lowercase());
    let reason = match code.as_deref() {
        Some("refresh_token_expired") => RefreshTokenFailedReason::Expired,
        Some("refresh_token_reused") => RefreshTokenFailedReason::Exhausted,
        Some("refresh_token_invalidated") => RefreshTokenFailedReason::Revoked,
        _ => RefreshTokenFailedReason::Other,
    };
    let deterministic_code = match code.as_deref() {
        Some(code @ ("invalid_request" | "invalid_client" | "invalid_grant"
            | "unauthorized_client" | "unsupported_grant_type" | "invalid_scope")) => Some(code),
        _ => None,
    };
    if status == StatusCode::UNAUTHORIZED
        || reason != RefreshTokenFailedReason::Other
        || (status == StatusCode::BAD_REQUEST && deterministic_code.is_some())
    {
        let message = match reason {
            RefreshTokenFailedReason::Expired => REFRESH_TOKEN_EXPIRED_MESSAGE,
            RefreshTokenFailedReason::Exhausted => REFRESH_TOKEN_REUSED_MESSAGE,
            RefreshTokenFailedReason::Revoked => REFRESH_TOKEN_INVALIDATED_MESSAGE,
            RefreshTokenFailedReason::Other => REFRESH_TOKEN_UNKNOWN_MESSAGE,
        };
        let message = deterministic_code.map_or_else(
            || message.to_owned(),
            |code| format!("{message} (OAuth error: {code})"),
        );
        Err(OAuthRefreshRequestError::Rejected {
            failure: RefreshTokenFailedError::new(reason, message),
            predecessor_may_have_rotated: matches!(
                code.as_deref(),
                Some("refresh_token_reused" | "invalid_grant")
            ),
        })
    } else {
        let message = if oversized {
            "OAuth endpoint rejected the request (response body exceeded the byte limit)".to_owned()
        } else {
            try_parse_error_message(&body)
        };
        Err(std::io::Error::other(format!("Failed to refresh token: {status}: {message}")).into())
    }
}

fn extract_refresh_token_error_code(body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }

    let Value::Object(map) = serde_json::from_str::<Value>(body).ok()? else {
        return None;
    };

    if let Some(error_value) = map.get("error") {
        match error_value {
            Value::Object(obj) => {
                if let Some(code) = obj.get("code").and_then(Value::as_str) {
                    return Some(code.to_string());
                }
            }
            Value::String(code) => {
                return Some(code.to_string());
            }
            _ => {}
        }
    }

    map.get("code").and_then(Value::as_str).map(str::to_string)
}

#[derive(Serialize)]
struct RefreshRequest {
    client_id: String,
    grant_type: &'static str,
    refresh_token: String,
}

pub(super) struct RefreshResponse {
    pub(super) id_token: Option<IdTokenInfo>,
    pub(super) access_token: Option<String>,
    pub(super) refresh_token: Option<String>,
}

impl RefreshResponse {
    fn from_json(value: Value) -> std::io::Result<Self> {
        let Value::Object(mut fields) = value else {
            return Err(malformed_refresh_response());
        };
        let refresh_token = match nonempty_refresh_field(fields.remove("refresh_token")) {
            Ok(refresh_token) => refresh_token,
            Err(()) => return Err(malformed_refresh_response()),
        };
        let access_token = nonempty_refresh_field(fields.remove("access_token"))
            .ok()
            .flatten()
            .filter(|token| usable_refresh_access_token(token));
        let id_token = nonempty_refresh_field(fields.remove("id_token")).and_then(|token| {
            token.map(|jwt| parse_chatgpt_jwt_claims(&jwt).map_err(|_| ())).transpose()
        });
        // Do not publish newly returned access/identity material from an
        // incomplete response. A well-formed rotated refresh token remains
        // valuable and must be committed independently of those fields.
        let (access_token, id_token) = match id_token {
            Ok(id_token) => (access_token, id_token),
            Err(()) => (None, None),
        };
        Ok(Self {
            id_token,
            access_token,
            refresh_token,
        })
    }
}

fn nonempty_refresh_field(value: Option<Value>) -> Result<Option<String>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(token)) if !token.trim().is_empty() => Ok(Some(token)),
        _ => Err(()),
    }
}

pub(super) fn usable_refresh_access_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|byte| byte.is_ascii_graphic())
        && access_token_expiration(token)
            .is_ok_and(|expiry| expiry.is_none_or(|expires_at| expires_at > Utc::now()))
}

#[derive(Debug, Error)]
#[error("OAuth refresh response did not contain usable replacement credentials")]
pub(super) struct MalformedRefreshResponse;

pub(super) fn malformed_refresh_response() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, MalformedRefreshResponse)
}

fn refresh_token_endpoint() -> String {
    std::env::var(REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR)
        .unwrap_or_else(|_| REFRESH_TOKEN_URL.to_string())
}
