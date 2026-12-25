//! Owns the response to each browser request made to the login server.

use std::io;
use std::sync::Arc;

use http::HeaderValue;
use http::Response;
use http::StatusCode;
use http::header::CACHE_CONTROL;
use http::header::CONTENT_TYPE;
use http::header::REFERRER_POLICY;
use http_body_util::Full;
use hyper::body::Bytes;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::auth::PreparedAuthCommit;
use crate::auth::error::oauth_error_category;
use crate::callback_params::LoginCallbackResult;
use crate::callback_params::login_callback_result_from_state;
use crate::error_page::oauth_callback_error_message;
use crate::error_page::render_login_error_page;
use crate::oauth_login::LoginAdmission;
use crate::oauth_login::ServerOptions;
use crate::oauth_login::ensure_workspace_allowed;
use crate::oauth_login::persist_tokens_async;
use crate::pkce::PkceCodes;
use crate::success_page::LoginSuccessRedirect;
use crate::success_page::compose_success_url;
use crate::token_exchange::exchange_code_for_tokens;
use super::CallbackResponse;
use super::LOGIN_INCOMPLETE;

pub(super) fn callback_response(status: StatusCode, body: impl Into<Bytes>) -> CallbackResponse {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

fn text_response(status: StatusCode, body: &'static str) -> CallbackResponse {
    let mut response = callback_response(status, body);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=UTF-8"),
    );
    response
}

fn html_response(body: Vec<u8>) -> CallbackResponse {
    let mut response = callback_response(StatusCode::OK, body);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

/// Internal callback handling outcome.
pub(super) enum HandledRequest {
    Response(CallbackResponse),
    Redirect {
        location: HeaderValue,
        result: LoginCallbackResult,
        local: bool,
    },
    ResponseAndExit {
        response: CallbackResponse,
        result: io::Result<()>,
    },
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_request(
    url_raw: &str,
    opts: &ServerOptions,
    redirect_uri: &str,
    pkce: &PkceCodes,
    actual_port: u16,
    state: &str,
    callback_completed: bool,
    prepared: Arc<PreparedAuthCommit>,
    admission: Arc<LoginAdmission>,
) -> HandledRequest {
    let parsed_url = match url::Url::parse(&format!("http://localhost{url_raw}")) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("URL parse error: {e}");
            return HandledRequest::Response(
                text_response(StatusCode::BAD_REQUEST, "Bad Request"),
            );
        }
    };
    let path = parsed_url.path().to_string();

    match path.as_str() {
        "/auth/callback" => {
            if callback_completed {
                return HandledRequest::Response(
                    text_response(StatusCode::OK, "Login already completed"),
                );
            }
            let params: std::collections::HashMap<String, String> =
                parsed_url.query_pairs().into_owned().collect();
            let has_code = params.get("code").is_some_and(|code| !code.is_empty());
            let has_state = params.get("state").is_some_and(|state| !state.is_empty());
            let has_error = params.get("error").is_some_and(|error| !error.is_empty());
            let callback_result = params
                .get("state")
                .and_then(|callback_state| login_callback_result_from_state(callback_state, state));
            let state_valid = callback_result.is_some();
            info!(
                target: super::LOG_TARGET, path = %path,
                has_code,
                has_state,
                has_error,
                state_valid,
                "received login callback"
            );
            if !state_valid {
                warn!(
                    target: super::LOG_TARGET, path = %path,
                    has_code,
                    has_state,
                    has_error,
                    "login callback state mismatch"
                );
                return HandledRequest::Response(
                    text_response(StatusCode::BAD_REQUEST, "State mismatch"),
                );
            }
            if let Some(error_code) = params.get("error") {
                let error_description = params.get("error_description").map(String::as_str);
                let message = oauth_callback_error_message(error_code, error_description);
                warn!(
                    target: super::LOG_TARGET, error_category = oauth_error_category(Some(error_code)),
                    has_error_description = error_description.is_some_and(|s| !s.trim().is_empty()),
                    "oauth callback returned error"
                );
                return login_error_response(
                    &message,
                    io::ErrorKind::PermissionDenied,
                    Some(error_code),
                    error_description,
                );
            }
            let code = match params.get("code") {
                Some(c) if !c.is_empty() => c.clone(),
                _ => {
                    return login_error_response(
                        "Missing authorization code. Sign-in could not be completed.",
                        io::ErrorKind::InvalidData,
                        Some("missing_authorization_code"),
                        /*error_description*/ None,
                    );
                }
            };
            let callback_result = callback_result.unwrap_or_default();

            match exchange_code_for_tokens(
                &opts.issuer,
                &opts.client_id,
                redirect_uri,
                pkce,
                &code,
                &opts.auth_route_config,
            )
            .await
            {
                Ok(tokens) => {
                    if let Err(message) = ensure_workspace_allowed(
                        opts.forced_chatgpt_workspace_id.as_deref(),
                        &tokens.id_token,
                    ) {
                        eprintln!("Workspace restriction error: {message}");
                        return login_error_response(
                            &message,
                            io::ErrorKind::PermissionDenied,
                            Some("workspace_restriction"),
                            /*error_description*/ None,
                        );
                    }
                    if let Err(err) =
                        persist_tokens_async(opts, tokens.clone(), prepared, Some(admission)).await
                    {
                        eprintln!("Persist error: {err}");
                        return login_error_response(
                            "Sign-in completed but credentials could not be saved locally.",
                            io::ErrorKind::Other,
                            Some("persist_failed"),
                            Some(&err.to_string()),
                        );
                    }

                    let redirect = compose_success_url(
                        actual_port,
                        &opts.issuer,
                        &tokens.id_token,
                        &tokens.access_token,
                        opts.codex_streamlined_login,
                        &opts.login_success_page,
                    );
                    let url = match &redirect {
                        LoginSuccessRedirect::Local(url) | LoginSuccessRedirect::Hosted(url) => url,
                    };
                    match HeaderValue::from_str(url) {
                        Ok(location) => HandledRequest::Redirect {
                            location,
                            result: callback_result,
                            local: matches!(redirect, LoginSuccessRedirect::Local(_)),
                        },
                        Err(_) => login_error_response(
                            "Sign-in completed but redirecting back to Codex failed.",
                            io::ErrorKind::Other,
                            Some("redirect_failed"),
                            /*error_description*/ None,
                        ),
                    }
                }
                Err(err) => {
                    error!(target: super::LOG_TARGET, "login callback token exchange failed");
                    login_error_response(
                        &format!("Token exchange failed: {err}"),
                        io::ErrorKind::Other,
                        Some("token_exchange_failed"),
                        /*error_description*/ None,
                    )
                }
            }
        }
        "/success" => {
            // This display-only URL is not proof of authentication. Only the validated
            // callback, after credentials are persisted, may enable local completion.
            if !callback_completed {
                return HandledRequest::Response(
                    text_response(StatusCode::FORBIDDEN, LOGIN_INCOMPLETE),
                );
            }
            let use_streamlined_success = parsed_url
                .query_pairs()
                .any(|(key, value)| key == "codex_streamlined_login" && value == "true");
            let body = if use_streamlined_success {
                include_str!("../assets/success.html")
            } else {
                include_str!("../assets/success_legacy.html")
            };
            HandledRequest::ResponseAndExit {
                response: html_response(body.as_bytes().to_vec()),
                result: Ok(()),
            }
        }
        _ => HandledRequest::Response(text_response(StatusCode::NOT_FOUND, "Not Found")),
    }
}

/// Builds a terminal callback response for login failures.
fn login_error_response(
    message: &str,
    kind: io::ErrorKind,
    error_code: Option<&str>,
    error_description: Option<&str>,
) -> HandledRequest {
    let body = render_login_error_page(message, error_code, error_description);
    HandledRequest::ResponseAndExit {
        response: html_response(body),
        result: Err(io::Error::new(kind, message.to_string())),
    }
}
