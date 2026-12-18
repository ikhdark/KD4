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
//! `oauth_login` shares workspace policy and credential commits with device login.
//! `error_page` renders browser failures; `token_exchange` keeps caller-facing error
//! detail separate from redacted structured logs.
//! Returned `io::Error` values still carry the detail needed by CLI/browser callers, while
//! structured logs only emit explicitly reviewed fields plus redacted URL/error values.
use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::auth::PreparedAuthCommit;
use crate::callback_params::LoginCallbackResult;
use crate::callback_params::login_callback_result_from_state;
use crate::default_client::originator;
use crate::error_page::oauth_callback_error_message;
use crate::error_page::render_login_error_page;
use crate::oauth_login::DEFAULT_PORT;
use crate::oauth_login::ServerOptions;
use crate::oauth_login::ensure_workspace_allowed;
use crate::oauth_login::normalize_login_options;
use crate::oauth_login::persist_tokens_async;
use crate::pkce::PkceCodes;
use crate::pkce::generate_pkce;
use crate::success_page::LoginSuccessRedirect;
use crate::success_page::compose_success_url;
use crate::token_exchange::exchange_code_for_tokens;
use crate::token_exchange::oauth_error_category;
use base64::Engine;
use http::HeaderValue;
use http::Response;
use http::StatusCode;
use http::header::CACHE_CONTROL;
use http::header::CONTENT_TYPE;
use http::header::LOCATION;
use http::header::REFERRER_POLICY;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use hyper_util::rt::TokioTimer;
use rand::Rng;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

// Keep in sync with the Codex CLI Hydra redirect URI allow-list.
const FALLBACK_PORT: u16 = 1457;
const DISPLAY_GRACE: Duration = Duration::from_secs(60);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 16;
type CallbackResponse = Response<Full<Bytes>>;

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

fn prepare_login(opts: &ServerOptions) -> io::Result<(TcpListener, Arc<PreparedAuthCommit>)> {
    let listener = bind_server(opts.port)?;
    let prepared = Arc::new(PreparedAuthCommit::new(&opts.codex_home)?);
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
                warn!(
                    error_category = oauth_error_category(Some(error_code)),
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
                    if let Err(err) = persist_tokens_async(
                        opts,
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
