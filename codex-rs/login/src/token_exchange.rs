//! Authorization-code exchange for browser and device login. Keep detailed
//! caller-facing errors separate from the redacted structured logs.

mod error_redaction;

use std::io;
use std::time::Duration;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::auth::error::oauth_error_category;
use crate::auth_body::OAUTH_ERROR_BODY_LIMIT;
use crate::auth_body::OAUTH_TOKEN_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::default_client::create_raw_auth_client_pool;
use crate::oauth_login::TOKEN_ENDPOINT_PATH;
use crate::outbound_proxy::AuthRouteConfig;
use crate::pkce::PkceCodes;
use error_redaction::parse_token_endpoint_error;
use error_redaction::redact_sensitive_error_url;
use error_redaction::sanitize_url_for_logging;

// Preserve the existing tracing filter for token exchange events.
const LOG_TARGET: &str = "codex_login::server";

/// Tokens returned by the OAuth authorization-code exchange.
#[derive(Clone, serde::Deserialize)]
pub(crate) struct ExchangedTokens {
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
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
    let client = create_raw_auth_client_pool(auth_route_config);
    let token_endpoint = format!("{}{TOKEN_ENDPOINT_PATH}", issuer.trim_end_matches('/'));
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
            token_endpoint_refused(status, err)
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
        return Err(token_endpoint_refused(status, detail));
    }

    let resp = bounded_auth_response(resp, "OAuth token exchange", OAUTH_TOKEN_BODY_LIMIT)
        .await
        .map_err(io::Error::other)?;
    let tokens: ExchangedTokens = resp.json().await.map_err(io::Error::other)?;
    crate::token_data::validate_chatgpt_tokens(&tokens.access_token, &tokens.refresh_token)?;
    info!(target: LOG_TARGET, %status, "oauth token exchange succeeded");
    Ok(tokens)
}

fn token_endpoint_refused(status: impl std::fmt::Display, detail: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("token endpoint returned status {status}: {detail}"))
}
