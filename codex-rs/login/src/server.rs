//! Local OAuth callback server for CLI login.
//!
//! This module runs the short-lived localhost server used by interactive sign-in.
//!
//! The callback flow has two competing responsibilities:
//!
//! - preserve enough backend and transport detail for developers, sysadmins, and support
//!   engineers to diagnose failed sign-ins
//! - avoid persisting secrets or sensitive URL/query data into normal application logs
//!
//! This module therefore keeps the user-facing error path and the structured-log path separate.
//! Returned `io::Error` values still carry the detail needed by CLI/browser callers, while
//! structured logs only emit explicitly reviewed fields plus redacted URL/error values.
use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;

use crate::auth::AuthDotJson;
use crate::auth::AuthKeyringBackendKind;
use crate::auth::PreparedAuthCommit;
use crate::callback_params::LoginCallbackResult;
use crate::callback_params::login_callback_result_from_state;
use crate::default_client::create_raw_auth_client;
use crate::default_client::create_raw_auth_client_pool;
use crate::default_client::originator;
use crate::outbound_proxy::AuthRouteConfig;
use crate::pkce::PkceCodes;
use crate::pkce::generate_pkce;
use crate::success_page::LoginSuccessPage;
use crate::success_page::LoginSuccessRedirect;
use crate::success_page::compose_success_url;
use crate::success_page::jwt_auth_claims;
use crate::token_data::TokenData;
use crate::token_data::parse_chatgpt_jwt_claims;
use base64::Engine;
use chrono::Utc;
use http::HeaderValue;
use http::Response;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::LOCATION;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use hyper_util::rt::TokioTimer;
use codex_config::types::AuthCredentialsStoreMode;
use codex_protocol::auth::AuthMode;
use codex_utils_template::Template;
use rand::Rng;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

pub(super) const DEFAULT_ISSUER: &str = "https://auth.openai.com";

const DEFAULT_PORT: u16 = 1455;
// Keep in sync with the Codex CLI Hydra redirect URI allow-list.
const FALLBACK_PORT: u16 = 1457;
const DISPLAY_GRACE: Duration = Duration::from_secs(60);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 16;
type CallbackResponse = Response<Full<Bytes>>;
static LOGIN_ERROR_PAGE_TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(include_str!("assets/error.html"))
        .unwrap_or_else(|err| panic!("login error page template must parse: {err}"))
});

/// Options for launching the local login callback server.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub codex_home: PathBuf,
    pub client_id: String,
    pub issuer: String,
    pub port: u16,
    pub open_browser: bool,
    pub force_state: Option<String>,
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,
    pub codex_streamlined_login: bool,
    pub login_success_page: LoginSuccessPage,
    pub cli_auth_credentials_store_mode: AuthCredentialsStoreMode,
    pub auth_keyring_backend_kind: AuthKeyringBackendKind,
    pub auth_route_config: AuthRouteConfig,
}

impl ServerOptions {
    /// Creates a server configuration with the default issuer and port.
    pub fn new(
        codex_home: PathBuf,
        client_id: String,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        cli_auth_credentials_store_mode: AuthCredentialsStoreMode,
        auth_keyring_backend_kind: AuthKeyringBackendKind,
        auth_route_config: AuthRouteConfig,
    ) -> Self {
        Self {
            codex_home,
            client_id,
            issuer: DEFAULT_ISSUER.to_string(),
            port: DEFAULT_PORT,
            open_browser: true,
            force_state: None,
            forced_chatgpt_workspace_id,
            codex_streamlined_login: false,
            login_success_page: LoginSuccessPage::default(),
            cli_auth_credentials_store_mode,
            auth_keyring_backend_kind,
            auth_route_config,
        }
    }
}

/// Handle for a running login callback server.
pub struct LoginServer {
    pub auth_url: String,
    pub actual_port: u16,
    _server_handle: tokio::task::JoinHandle<io::Result<LoginCallbackResult>>,
    completion: tokio::sync::oneshot::Receiver<io::Result<LoginCallbackResult>>,
    cancel_on_drop: CancelUnfinishedLogin,
}

impl LoginServer {
    /// Waits for the login callback loop to finish.
    pub async fn block_until_done(mut self) -> io::Result<()> {
        // The CLI owns the runtime: credential commit alone is too early to
        // exit while the browser still needs the local redirect/success page.
        // App-server callers keep the commit-only callback-metadata API below.
        (&mut self._server_handle)
            .await
            .map_err(|err| io::Error::other(format!("login server thread panicked: {err:?}")))?
            .map(|_| ())
    }

    /// Waits for login to finish and returns allowlisted callback metadata.
    pub async fn block_until_done_with_callback_result(mut self) -> io::Result<LoginCallbackResult> {
        (&mut self.completion)
            .await
            .map_err(|err| io::Error::other(format!("login server thread panicked: {err:?}")))?
    }

    /// Requests shutdown of the callback server.
    pub fn cancel(&self) {
        self.cancel_on_drop.0.shutdown();
    }

    /// Returns a cloneable cancel handle for the running server.
    pub fn cancel_handle(&self) -> ShutdownHandle {
        self.cancel_on_drop.0.clone()
    }
}

struct CancelUnfinishedLogin(ShutdownHandle);

impl Drop for CancelUnfinishedLogin {
    fn drop(&mut self) {
        // The admission gate leaves committed (or committing) logins alone,
        // including the browser grace after a callback-result waiter returns.
        self.0.shutdown();
    }
}

/// Handle used to signal the login server loop to exit.
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    shutdown_notify: Arc<tokio::sync::Notify>,
    admission: Arc<std::sync::atomic::AtomicU8>,
}

impl ShutdownHandle {
    /// Signals the login loop to terminate.
    pub fn shutdown(&self) {
        self.try_cancel();
    }

    /// Cancellation is accepted only before the credential commit is admitted.
    pub fn try_cancel(&self) -> bool {
        if self
            .admission
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            self.shutdown_notify.notify_one();
            true
        } else {
            false
        }
    }
}

/// Starts a local callback server and returns the browser auth URL.
pub fn run_login_server(mut opts: ServerOptions) -> io::Result<LoginServer> {
    normalize_login_options(&mut opts)?;
    let (listener, prepared) = prepare_login(&opts)?;
    start_login_server(opts, listener, prepared)
}

/// Bind and capture credential-store authority outside the async worker.
pub async fn run_login_server_async(mut opts: ServerOptions) -> io::Result<LoginServer> {
    normalize_login_options(&mut opts)?;
    let (opts, listener, prepared) = tokio::task::spawn_blocking(move || {
        let (listener, prepared) = prepare_login(&opts)?;
        Ok::<_, io::Error>((opts, listener, prepared))
    })
    .await
    .map_err(io::Error::other)??;
    start_login_server(opts, listener, prepared)
}

pub(crate) fn normalize_login_options(opts: &mut ServerOptions) -> io::Result<()> {
    let issuer = url::Url::parse(&opts.issuer)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid OAuth issuer"))?;
    let context = crate::auth::OAuthContext {
        issuer: issuer.as_str().trim_end_matches('/').to_owned(),
        client_id: opts.client_id.clone(),
    };
    context.endpoint("/oauth/token")?;
    opts.issuer = context.issuer;
    Ok(())
}

fn prepare_login(opts: &ServerOptions) -> io::Result<(TcpListener, Arc<PreparedAuthCommit>)> {
    let listener = bind_server(opts.port)?;
    let prepared = Arc::new(PreparedAuthCommit::new(
        &opts.codex_home,
        opts.cli_auth_credentials_store_mode,
        opts.auth_keyring_backend_kind,
    )?);
    Ok((listener, prepared))
}

fn start_login_server(
    opts: ServerOptions,
    listener: TcpListener,
    prepared: Arc<PreparedAuthCommit>,
) -> io::Result<LoginServer> {
    let actual_port = listener.local_addr()?.port();
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let admission = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let (completion_tx, completion) = oneshot::channel();
    let pkce = generate_pkce();
    let state = opts.force_state.clone().unwrap_or_else(generate_state);

    let redirect_uri = format!("http://localhost:{actual_port}/auth/callback");
    let auth_url = build_authorize_url(
        &opts.issuer,
        &opts.client_id,
        &redirect_uri,
        &pkce,
        &state,
        opts.forced_chatgpt_workspace_id.as_deref(),
    );
    let open_browser = opts.open_browser;
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());
    let server_handle = {
        let shutdown_notify = shutdown_notify.clone();
        let admission = admission.clone();
        tokio::spawn(async move {
            let (requests, mut incoming) = mpsc::channel::<CallbackRequest>(MAX_CONNECTIONS);
            let mut connections = JoinSet::new();
            let mut completion_tx = Some(completion_tx);
            let mut callback_result: Option<LoginCallbackResult> = None;
            let mut display_deadline = None;
            let result = loop {
                tokio::select! {
                    biased;
                    _ = shutdown_notify.notified() => {
                        break Err(io::Error::new(io::ErrorKind::Interrupted, "Login cancelled"));
                    }
                    _ = wait_for_display_deadline(display_deadline) => {
                        break callback_result.ok_or_else(|| io::Error::other("Login was not completed"));
                    }
                    Some(req) = incoming.recv() => {
                        let response = tokio::select! {
                            biased;
                            _ = shutdown_notify.notified() => {
                                break Err(io::Error::new(io::ErrorKind::Interrupted, "Login cancelled"));
                            }
                            _ = wait_for_display_deadline(display_deadline) => {
                                break callback_result.ok_or_else(|| io::Error::other("Login was not completed"));
                            }
                            response = process_request(
                                &req.url,
                                &opts,
                                &redirect_uri,
                                &pkce,
                                actual_port,
                                &state,
                                callback_result.is_some(),
                                prepared.clone(),
                                admission.clone(),
                            ) => response,
                        };

                        let (response, exit, local_redirect) = match response {
                            HandledRequest::Response(response) => (response, None, false),
                            HandledRequest::Redirect { location, result, local } => {
                                if let Some(tx) = completion_tx.take() {
                                    let _ = tx.send(Ok(result));
                                }
                                callback_result = Some(result);
                                if local {
                                    display_deadline = Some(Instant::now() + DISPLAY_GRACE);
                                }
                                let mut response = callback_response(StatusCode::FOUND, Bytes::new());
                                response.headers_mut().insert(LOCATION, location);
                                (response, (!local).then_some(Ok(result)), local)
                            }
                            HandledRequest::ResponseAndExit { response, result } => {
                                let result = result.and_then(|()| {
                                    callback_result.ok_or_else(|| io::Error::other("Login was not completed"))
                                });
                                (response, Some(result), false)
                            }
                        };

                        let delivered = tokio::select! {
                            biased;
                            _ = shutdown_notify.notified() => {
                                break Err(io::Error::new(io::ErrorKind::Interrupted, "Login cancelled"));
                            }
                            _ = wait_for_display_deadline(display_deadline) => {
                                break callback_result.ok_or_else(|| io::Error::other("Login was not completed"));
                            }
                            result = req.send(response) => result,
                        };
                        if let Err(err) = delivered {
                            warn!("failed to send local login HTTP response: {err}");
                            // A committed login does not need to wait for /success
                            // when the local redirect could not be written.
                            if local_redirect {
                                break callback_result.ok_or_else(|| io::Error::other("Login was not completed"));
                            }
                        }
                        if let Some(result) = exit {
                            break result;
                        }
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                    accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                        let (stream, _) = match accepted {
                            Ok(accepted) => accepted,
                            Err(err) if matches!(
                                err.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                            ) => continue,
                            Err(err) => break Err(err),
                        };
                        connections.spawn(serve_callback_connection(stream, requests.clone()));
                    }
                }
            };

            // Each connection owns an async socket, so aborting and draining
            // actually closes outstanding I/O before a replacement can bind.
            drop(listener);
            connections.shutdown().await;
            if let Some(tx) = completion_tx.take() {
                let terminal = result
                    .as_ref()
                    .map(Clone::clone)
                    .map_err(|err| io::Error::new(err.kind(), err.to_string()));
                let _ = tx.send(terminal);
            }
            result
        })
    };

    if open_browser {
        let browser_url = auth_url.clone();
        // Some launchers wait until the browser exits. Do not keep Tokio's
        // runtime (including its blocking pool on shutdown) waiting for them.
        let launch = thread::Builder::new().name("codex-login-browser".into()).spawn(move || {
            if webbrowser::open(&browser_url).is_err() {
                warn!("could not open the login browser; open the authorization URL manually");
            }
        });
        if let Err(err) = launch {
            warn!("could not start the login browser launcher: {err}; open the authorization URL manually");
        }
    }

    Ok(LoginServer {
        auth_url,
        actual_port,
        _server_handle: server_handle,
        completion,
        cancel_on_drop: CancelUnfinishedLogin(ShutdownHandle {
            shutdown_notify,
            admission,
        }),
    })
}

async fn wait_for_display_deadline(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

struct CallbackRequest {
    url: String,
    response: oneshot::Sender<CallbackResponse>,
    // Abort the socket on timeout or if the login loop abandons this request.
    _close: tokio_util::sync::DropGuard,
    delivered: oneshot::Receiver<io::Result<()>>,
}

impl CallbackRequest {
    async fn send(self, response: CallbackResponse) -> io::Result<()> {
        let Self { response: tx, _close, delivered, .. } = self;
        tx.send(response)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "browser disconnected"))?;
        tokio::time::timeout(RESPONSE_TIMEOUT, delivered)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "login response timed out"))?
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "browser connection closed"))?
    }
}

async fn serve_callback_connection(
    stream: tokio::net::TcpStream,
    requests: mpsc::Sender<CallbackRequest>,
) {
    let close = CancellationToken::new();
    let (delivery, delivered) = oneshot::channel();
    // HTTP keep-alive is disabled: one request owns the delivery receipt.
    let delivered = std::sync::Mutex::new(Some(delivered));
    let service = hyper::service::service_fn(|request: hyper::Request<hyper::body::Incoming>| {
        let requests = requests.clone();
        let close = close.clone();
        let delivered = delivered.lock().ok().and_then(|mut rx| rx.take());
        async move {
            let Some(delivered) = delivered else {
                return Ok::<_, Infallible>(callback_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Bytes::new(),
                ));
            };
            let (response, rx) = oneshot::channel();
            let req = CallbackRequest {
                url: request.uri().to_string(),
                response,
                _close: close.drop_guard(),
                delivered,
            };
            drop(request);
            if requests.send(req).await.is_ok() && let Ok(response) = rx.await {
                return Ok::<_, Infallible>(response);
            }
            Ok(callback_response(StatusCode::SERVICE_UNAVAILABLE, Bytes::new()))
        }
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(RESPONSE_TIMEOUT)
        // A browser may finish writing the callback before reading the response.
        .half_close(true)
        .serve_connection(TokioIo::new(stream), service);
    tokio::select! {
        result = connection => {
            let _ = delivery.send(result.map_err(io::Error::other));
        }
        _ = close.cancelled() => {}
    }
}

fn callback_response(status: StatusCode, body: impl Into<Bytes>) -> CallbackResponse {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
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
enum HandledRequest {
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
async fn process_request(
    url_raw: &str,
    opts: &ServerOptions,
    redirect_uri: &str,
    pkce: &PkceCodes,
    actual_port: u16,
    state: &str,
    callback_completed: bool,
    prepared: Arc<PreparedAuthCommit>,
    admission: Arc<std::sync::atomic::AtomicU8>,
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
                path = %path,
                has_code,
                has_state,
                has_error,
                state_valid,
                "received login callback"
            );
            if !state_valid {
                warn!(
                    path = %path,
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
                eprintln!("OAuth callback error: {message}");
                warn!(
                    error_code,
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
                    // Obtain API key via token-exchange and persist
                    let api_key = obtain_api_key(
                        &opts.issuer,
                        &opts.client_id,
                        &tokens.id_token,
                        &opts.auth_route_config,
                    )
                    .await
                    .ok();
                    if let Err(err) = persist_tokens_async(
                        opts,
                        api_key.clone(),
                        tokens.id_token.clone(),
                        tokens.access_token.clone(),
                        tokens.refresh_token.clone(),
                        prepared,
                        Some(admission),
                    )
                    .await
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
                    eprintln!("Token exchange error: {err}");
                    error!("login callback token exchange failed");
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
                    text_response(StatusCode::FORBIDDEN, "Login was not completed"),
                );
            }
            let use_streamlined_success = parsed_url
                .query_pairs()
                .any(|(key, value)| key == "codex_streamlined_login" && value == "true");
            let body = if use_streamlined_success {
                include_str!("assets/success.html")
            } else {
                include_str!("assets/success_legacy.html")
            };
            HandledRequest::ResponseAndExit {
                response: html_response(body.as_bytes().to_vec()),
                result: Ok(()),
            }
        }
        "/cancel" if callback_completed => HandledRequest::Response(
            text_response(StatusCode::OK, "Login already completed"),
        ),
        "/cancel" => HandledRequest::ResponseAndExit {
            response: text_response(StatusCode::OK, "Login cancelled"),
            result: Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Login cancelled",
            )),
        },
        _ => HandledRequest::Response(text_response(StatusCode::NOT_FOUND, "Not Found")),
    }
}

fn build_authorize_url(
    issuer: &str,
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
    state: &str,
    forced_chatgpt_workspace_ids: Option<&[String]>,
) -> String {
    let mut query = vec![
        ("response_type".to_string(), "code".to_string()),
        ("client_id".to_string(), client_id.to_string()),
        ("redirect_uri".to_string(), redirect_uri.to_string()),
        (
            "scope".to_string(),
            "openid profile email offline_access api.connectors.read api.connectors.invoke"
                .to_string(),
        ),
        (
            "code_challenge".to_string(),
            pkce.code_challenge.to_string(),
        ),
        ("code_challenge_method".to_string(), "S256".to_string()),
        ("id_token_add_organizations".to_string(), "true".to_string()),
        ("codex_cli_simplified_flow".to_string(), "true".to_string()),
        ("state".to_string(), state.to_string()),
        ("originator".to_string(), originator().value),
    ];
    if let Some(workspace_ids) = forced_chatgpt_workspace_ids {
        query.push(("allowed_workspace_id".to_string(), workspace_ids.join(",")));
    }
    let qs = query
        .into_iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(&v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{issuer}/oauth/authorize?{qs}")
}

fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn bind_server(port: u16) -> io::Result<TcpListener> {
    const MAX_ATTEMPTS: u32 = 10;
    const RETRY_DELAY: Duration = Duration::from_millis(200);
    let bind = |port| TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    for attempt in 1..=MAX_ATTEMPTS {
        let err = match bind(port) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                return Ok(listener);
            }
            Err(err) if err.kind() == io::ErrorKind::AddrInUse && port == DEFAULT_PORT => {
                // Never send cancellation to another sign-in (or unrelated
                // service). The default and fallback are registered redirects.
                match bind(FALLBACK_PORT) {
                    Ok(listener) => {
                        listener.set_nonblocking(true)?;
                        warn!("default login callback port is unavailable; using the registered fallback port");
                        return Ok(listener);
                    }
                    Err(err) => err,
                }
            }
            Err(err) => err,
        };
        if err.kind() != io::ErrorKind::AddrInUse {
            return Err(err);
        }
        if attempt == MAX_ATTEMPTS {
            let ports = if port == DEFAULT_PORT {
                format!("{DEFAULT_PORT} and {FALLBACK_PORT}")
            } else {
                port.to_string()
            };
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("Login callback port(s) {ports} already in use"),
            ));
        }
        thread::sleep(RETRY_DELAY);
    }
    unreachable!("bind loop returns on its final attempt")
}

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
        warn!("oauth token exchange timed out");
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
    info!(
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
            error!(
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
        const ERROR_BODY_LIMIT: usize = 8 * 1024;
        let mut body = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            let err = redact_sensitive_error_url(err);
            io::Error::other(format!("token endpoint returned status {status}: {err}"))
        })? {
            let remaining = ERROR_BODY_LIMIT - body.len();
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
        warn!(
            %status,
            error_code = detail.error_code.as_deref().unwrap_or("unknown"),
            error_message = detail.error_message.as_deref().unwrap_or("unknown"),
            "oauth token exchange returned non-success status"
        );
        return Err(io::Error::other(format!(
            "token endpoint returned status {status}: {detail}"
        )));
    }

    let tokens: TokenResponse = resp.json().await.map_err(io::Error::other)?;
    info!(%status, "oauth token exchange succeeded");
    Ok(ExchangedTokens {
        id_token: tokens.id_token,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
    })
}

/// Persists exchanged credentials using the configured local auth store.
pub(crate) async fn persist_tokens_async(
    opts: &ServerOptions,
    api_key: Option<String>,
    id_token: String,
    access_token: String,
    refresh_token: String,
    prepared: Arc<PreparedAuthCommit>,
    admission: Option<Arc<std::sync::atomic::AtomicU8>>,
) -> io::Result<()> {
    // Reuse existing synchronous logic but run it off the async runtime.
    let oauth_context = (opts.issuer != DEFAULT_ISSUER || opts.client_id != crate::auth::CLIENT_ID)
        .then(|| crate::auth::OAuthContext {
            issuer: opts.issuer.clone(),
            client_id: opts.client_id.clone(),
        });
    if let Some(context) = &oauth_context {
        context.endpoint("/oauth/token")?;
    }
    tokio::task::spawn_blocking(move || {
        let mut tokens = TokenData {
            id_token: parse_chatgpt_jwt_claims(&id_token).map_err(io::Error::other)?,
            access_token,
            refresh_token,
            account_id: None,
        };
        if let Some(acc) = jwt_auth_claims(&id_token)
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
        {
            tokens.account_id = Some(acc.to_string());
        }
        let auth = AuthDotJson {
            oauth_context,
            auth_mode: Some(AuthMode::Chatgpt),
            openai_api_key: api_key,
            tokens: Some(tokens),
            last_refresh: Some(Utc::now()),
            agent_identity: None,
            personal_access_token: None,
            bedrock_api_key: None,
        };
        if let Some(admission) = admission
            && admission
                .compare_exchange(
                    0,
                    2,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Login cancelled before credential commit",
            ));
        }
        prepared.save(&auth)
    })
    .await
    .map_err(|e| io::Error::other(format!("persist task failed: {e}")))?
}

/// Validates the ID token against an optional workspace restriction.
pub(crate) fn ensure_workspace_allowed(
    expected: Option<&[String]>,
    id_token: &str,
) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };

    let claims = jwt_auth_claims(id_token);
    let Some(actual) = claims.get("chatgpt_account_id").and_then(JsonValue::as_str) else {
        return Err("Login is restricted to a specific workspace, but the token did not include an chatgpt_account_id claim.".to_string());
    };

    ensure_workspace_account_allowed(Some(expected), actual)
}

/// Validates an already known ChatGPT account ID against an optional workspace restriction.
///
/// PAT login calls this directly because `/whoami` supplies the account ID without an ID token.
pub(crate) fn ensure_workspace_account_allowed(
    expected: Option<&[String]>,
    actual: &str,
) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };

    if expected.iter().any(|workspace_id| workspace_id == actual) {
        Ok(())
    } else {
        Err(format!(
            "Login is restricted to workspace id(s) {}.",
            expected.join(", ")
        ))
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

/// Returns true when the OAuth callback represents a missing Codex entitlement.
fn is_missing_codex_entitlement_error(error_code: &str, error_description: Option<&str>) -> bool {
    error_code == "access_denied"
        && error_description.is_some_and(|description| {
            description
                .to_ascii_lowercase()
                .contains("missing_codex_entitlement")
        })
}

/// Converts OAuth callback errors into a user-facing message.
fn oauth_callback_error_message(error_code: &str, error_description: Option<&str>) -> String {
    if is_missing_codex_entitlement_error(error_code, error_description) {
        return "Codex is not enabled for your workspace. Contact your workspace administrator to request access to Codex.".to_string();
    }

    if let Some(description) = error_description
        && !description.trim().is_empty()
    {
        return format!("Sign-in failed: {description}");
    }

    format!("Sign-in failed: {error_code}")
}

/// Extracts token endpoint error detail for both structured logging and caller-visible errors.
///
/// Parsed JSON fields are safe to log individually. If the response is not JSON, the raw body is
/// preserved only for the returned error path so the CLI/browser can still surface the backend
/// detail, while the structured log path continues to use the explicitly parsed safe fields above.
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
    // surface the backend detail users and admins need, but keep that text out of structured logs
    // by only logging explicitly parsed fields above and avoiding `%err` logging at the callback
    // layer.
    TokenEndpointErrorDetail {
        error_code: None,
        error_message: None,
        display_message: trimmed.to_string(),
    }
}

/// Renders the branded error page used by callback failures.
fn render_login_error_page(
    message: &str,
    error_code: Option<&str>,
    error_description: Option<&str>,
) -> Vec<u8> {
    let code = error_code.unwrap_or("unknown_error");
    let (title, display_message, display_description, help_text) =
        if is_missing_codex_entitlement_error(code, error_description) {
            (
                "You do not have access to Codex".to_string(),
                "This account is not currently authorized to use Codex in this workspace."
                    .to_string(),
                "Contact your workspace administrator to request access to Codex.".to_string(),
                "Contact your workspace administrator to get access to Codex, then return to Codex and try again."
                    .to_string(),
            )
        } else {
            (
                "Sign-in could not be completed".to_string(),
                message.to_string(),
                error_description.unwrap_or(message).to_string(),
                "Return to Codex to retry, switch accounts, or contact your workspace admin if access is restricted."
                    .to_string(),
            )
        };
    LOGIN_ERROR_PAGE_TEMPLATE
        .render([
            ("error_title", html_escape(&title)),
            ("error_message", html_escape(&display_message)),
            ("error_code", html_escape(code)),
            ("error_description", html_escape(&display_description)),
            ("error_help", html_escape(&help_text)),
        ])
        .unwrap_or_else(|err| panic!("login error page template must render: {err}"))
        .into_bytes()
}

/// Escapes error strings before inserting them into HTML.
fn html_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Exchanges an authenticated ID token for an API-key style access token.
pub(crate) async fn obtain_api_key(
    issuer: &str,
    client_id: &str,
    id_token: &str,
    auth_route_config: &AuthRouteConfig,
) -> io::Result<String> {
    const OPTIONAL_API_KEY_TIMEOUT: Duration = Duration::from_secs(5);
    tokio::time::timeout(
        OPTIONAL_API_KEY_TIMEOUT,
        exchange_id_token_for_api_key(issuer, client_id, id_token, auth_route_config),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "optional API key exchange timed out"))?
}

async fn exchange_id_token_for_api_key(
    issuer: &str,
    client_id: &str,
    id_token: &str,
    auth_route_config: &AuthRouteConfig,
) -> io::Result<String> {
    #[derive(serde::Deserialize)]
    struct ExchangeResp {
        access_token: String,
    }
    let token_endpoint = format!("{}/oauth/token", issuer.trim_end_matches('/'));
    let client = create_raw_auth_client(&token_endpoint, auth_route_config).await?;
    let resp = client
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type={}&client_id={}&requested_token={}&subject_token={}&subject_token_type={}",
            urlencoding::encode("urn:ietf:params:oauth:grant-type:token-exchange"),
            urlencoding::encode(client_id),
            urlencoding::encode("openai-api-key"),
            urlencoding::encode(id_token),
            urlencoding::encode("urn:ietf:params:oauth:token-type:id_token")
        ))
        .send()
        .await
        .map_err(io::Error::other)?;
    if !resp.status().is_success() {
        return Err(io::Error::other(format!(
            "api key exchange failed with status {}",
            resp.status()
        )));
    }
    let body: ExchangeResp = resp.json().await.map_err(io::Error::other)?;
    Ok(body.access_token)
}
