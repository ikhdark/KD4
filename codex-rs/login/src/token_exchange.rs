//! Authorization-code exchange for browser and device login. Keep detailed
//! caller-facing errors separate from the redacted structured logs.

use serde_json::Value as JsonValue;
use std::io;
use std::time::Duration;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::auth_body::OAUTH_ERROR_BODY_LIMIT;
use crate::auth_body::OAUTH_TOKEN_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::default_client::create_raw_auth_client_pool;
use crate::outbound_proxy::AuthRouteConfig;
use crate::pkce::PkceCodes;

// Preserve the existing tracing filter for token exchange events.
const LOG_TARGET: &str = "codex_login::server";

/// Tokens returned by the OAuth authorization-code exchange.
pub(crate) struct ExchangedTokens {
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TokenEndpointErrorDetail {
    error_code: Option<String>,
    error_message: Option<String>,
    display_message: String,
}

impl std::fmt::Display for TokenEndpointErrorDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.display_message.fmt(f)
    }
}

const REDACTED_URL_VALUE: &str = "<redacted>";
const SENSITIVE_URL_QUERY_KEYS: &[&str] = &[
    "access_token",
    "api_key",
    "client_secret",
    "code",
    "code_verifier",
    "id_token",
    "key",
    "refresh_token",
    "requested_token",
    "state",
    "subject_token",
    "token",
];

fn redact_sensitive_query_value(key: &str, value: &str) -> String {
    if SENSITIVE_URL_QUERY_KEYS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(key))
    {
        REDACTED_URL_VALUE.to_string()
    } else {
        value.to_string()
    }
}

/// Redacts URL components that commonly carry auth secrets while preserving the host/path shape.
///
/// This keeps developer-facing logs useful for debugging transport failures without persisting
/// tokens, callback codes, fragments, or embedded credentials.
fn redact_sensitive_url_parts(url: &mut url::Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);

    let query_pairs = url
        .query_pairs()
        .map(|(key, value)| {
            let key = key.into_owned();
            let value = value.into_owned();
            (key.clone(), redact_sensitive_query_value(&key, &value))
        })
        .collect::<Vec<_>>();

    if query_pairs.is_empty() {
        url.set_query(None);
        return;
    }

    let redacted_query = query_pairs
        .into_iter()
        .fold(
            url::form_urlencoded::Serializer::new(String::new()),
            |mut serializer, (key, value)| {
                serializer.append_pair(&key, &value);
                serializer
            },
        )
        .finish();
    url.set_query(Some(&redacted_query));
}

/// Redacts any URL attached to an HTTP transport error before it is logged or returned.
fn redact_sensitive_error_url(
    mut err: codex_http_client::HttpError,
) -> codex_http_client::HttpError {
    if let Some(url) = err.url_mut() {
        redact_sensitive_url_parts(url);
    }
    err
}

/// Sanitizes a free-form URL string for structured logging.
///
/// This is used for caller-supplied issuer values, which may contain credentials or query
/// parameters on non-default deployments.
fn sanitize_url_for_logging(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut url) => {
            redact_sensitive_url_parts(&mut url);
            url.to_string()
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

/// Exchanges an authorization code for tokens.
///
/// The returned error remains suitable for user-facing CLI/browser surfaces, so backend-provided
/// non-JSON error text is preserved there. Structured logging stays narrower: it logs reviewed
/// fields from parsed token responses and redacted transport errors, but does not log the final
/// callback-layer `%err` string.
///
/// Like the device user-code request, the exchange is bounded: a token endpoint
/// that accepts the connection but never finishes its response must not hold the
/// browser callback or the device login forever.
pub(crate) async fn exchange_code_for_tokens(
    issuer: &str,
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
    code: &str,
    auth_route_config: &AuthRouteConfig,
) -> io::Result<ExchangedTokens> {
    const TOKEN_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
    tokio::time::timeout(
        TOKEN_EXCHANGE_TIMEOUT,
        exchange_code_for_tokens_unbounded(
            issuer,
            client_id,
            redirect_uri,
            pkce,
            code,
            auth_route_config,
        ),
    )
    .await
    .map_err(|_| {
        warn!(target: LOG_TARGET, "oauth token exchange timed out");
        io::Error::new(
            io::ErrorKind::TimedOut,
            "token exchange timed out after 30 seconds",
        )
    })?
}

async fn exchange_code_for_tokens_unbounded(
    issuer: &str,
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
    code: &str,
    auth_route_config: &AuthRouteConfig,
) -> io::Result<ExchangedTokens> {
    #[derive(serde::Deserialize)]
    struct TokenResponse {
        id_token: String,
        access_token: String,
        refresh_token: String,
    }

    let client = create_raw_auth_client_pool(auth_route_config);
    let token_endpoint = format!("{}/oauth/token", issuer.trim_end_matches('/'));
    info!(target: LOG_TARGET,
        issuer = %sanitize_url_for_logging(issuer),
        token_endpoint = %sanitize_url_for_logging(&token_endpoint),
        redirect_uri = %redirect_uri,
        "starting oauth token exchange"
    );
    let resp = client
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
            urlencoding::encode(code),
            urlencoding::encode(redirect_uri),
            urlencoding::encode(client_id),
            urlencoding::encode(&pkce.code_verifier)
        ))
        .send()
        .await;
    let mut resp = match resp {
        Ok(resp) => resp,
        Err(error) => {
            let codex_http_client::RouteAwareRequestError::Request(error) = error else {
                return Err(io::Error::other(format!(
                    "auth route failure: {}",
                    error.safe_category()
                )));
            };
            let error = redact_sensitive_error_url(error);
            error!(target: LOG_TARGET,
                is_timeout = error.is_timeout(),
                is_connect = error.is_connect(),
                is_request = error.is_request(),
                error = %error,
                "oauth token exchange transport failure"
            );
            return Err(io::Error::other(error));
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let mut body = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            let err = redact_sensitive_error_url(err);
            io::Error::other(format!("token endpoint returned status {status}: {err}"))
        })? {
            let remaining = OAUTH_ERROR_BODY_LIMIT - body.len();
            body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
            if chunk.len() > remaining {
                truncated = true;
                break;
            }
        }
        let mut detail = parse_token_endpoint_error(&String::from_utf8_lossy(&body));
        if truncated {
            detail.display_message.push_str(" [response truncated]");
        }
        warn!(target: LOG_TARGET,
            %status,
            error_category = oauth_error_category(detail.error_code.as_deref()),
            has_error_message = detail.error_message.is_some(),
            truncated,
            "oauth token exchange returned non-success status"
        );
        return Err(io::Error::other(format!(
            "token endpoint returned status {status}: {detail}"
        )));
    }

    let resp = bounded_auth_response(resp, "OAuth token exchange", OAUTH_TOKEN_BODY_LIMIT)
        .await
        .map_err(io::Error::other)?;
    let tokens: TokenResponse = resp.json().await.map_err(io::Error::other)?;
    crate::token_data::validate_chatgpt_tokens(&tokens.access_token, Some(&tokens.refresh_token))?;
    info!(target: LOG_TARGET, %status, "oauth token exchange succeeded");
    Ok(ExchangedTokens {
        id_token: tokens.id_token,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
    })
}

pub(crate) fn oauth_error_category(code: Option<&str>) -> &'static str {
    match code {
        None => "missing",
        Some("access_denied") => "access_denied",
        Some("invalid_client") => "invalid_client",
        Some("invalid_grant") => "invalid_grant",
        Some("invalid_request") => "invalid_request",
        Some("invalid_scope") => "invalid_scope",
        Some("server_error") => "server_error",
        Some("temporarily_unavailable") => "temporarily_unavailable",
        Some("unauthorized_client") => "unauthorized_client",
        Some("unsupported_grant_type") => "unsupported_grant_type",
        Some("unsupported_response_type") => "unsupported_response_type",
        Some(_) => "other",
    }
}

/// Extracts caller-visible detail. Never log these server-supplied strings verbatim.
fn parse_token_endpoint_error(body: &str) -> TokenEndpointErrorDetail {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return TokenEndpointErrorDetail {
            error_code: None,
            error_message: None,
            display_message: "unknown error".to_string(),
        };
    }

    let parsed = serde_json::from_str::<JsonValue>(trimmed).ok();
    if let Some(json) = parsed {
        let error_code = json
            .get("error")
            .and_then(JsonValue::as_str)
            .filter(|error_code| !error_code.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                json.get("error")
                    .and_then(JsonValue::as_object)
                    .and_then(|error_obj| error_obj.get("code"))
                    .and_then(JsonValue::as_str)
                    .filter(|code| !code.trim().is_empty())
                    .map(ToString::to_string)
            });
        if let Some(description) = json.get("error_description").and_then(JsonValue::as_str)
            && !description.trim().is_empty()
        {
            return TokenEndpointErrorDetail {
                error_code,
                error_message: Some(description.to_string()),
                display_message: description.to_string(),
            };
        }
        if let Some(error_obj) = json.get("error")
            && let Some(message) = error_obj.get("message").and_then(JsonValue::as_str)
            && !message.trim().is_empty()
        {
            return TokenEndpointErrorDetail {
                error_code,
                error_message: Some(message.to_string()),
                display_message: message.to_string(),
            };
        }
        if let Some(error_code) = error_code {
            return TokenEndpointErrorDetail {
                display_message: error_code.clone(),
                error_code: Some(error_code),
                error_message: None,
            };
        }
    }

    // Preserve non-JSON token-endpoint bodies for the returned error so CLI/browser flows still
    // surface the backend detail users and admins need without copying it into structured logs.
    TokenEndpointErrorDetail {
        error_code: None,
        error_message: None,
        display_message: trimmed.to_string(),
    }
}
