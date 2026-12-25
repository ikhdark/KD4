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
mod oauth_callback;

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
use crate::default_client::originator;
use crate::oauth_login::DEFAULT_PORT;
use crate::oauth_login::LoginAdmission;
use crate::oauth_login::ServerOptions;
use crate::oauth_login::normalize_login_options;
use crate::pkce::PkceCodes;
use crate::pkce::generate_pkce;
use base64::Engine;
use http::Response;
use http::StatusCode;
use http::header::LOCATION;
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
use tracing::warn;
use oauth_callback::HandledRequest;
use oauth_callback::callback_response;
use oauth_callback::process_request;

pub const LOGIN_INCOMPLETE: &str = "Login was not completed";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
            .map_err(server_thread_panicked)?
            .map(|_| ())
    }

    /// Waits for login to finish and returns allowlisted callback metadata.
    pub async fn block_until_done_with_callback_result(mut self) -> io::Result<LoginCallbackResult> {
        (&mut self.completion)
            .await
            .map_err(server_thread_panicked)?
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
    admission: Arc<LoginAdmission>,
}

impl ShutdownHandle {
    /// Signals the login loop to terminate.
    pub fn shutdown(&self) {
        self.try_cancel();
    }

    /// Cancellation is accepted only before the credential commit is admitted.
    pub fn try_cancel(&self) -> bool {
        if self.admission.try_claim() {
            self.shutdown_notify.notify_one();
            true
        } else {
            false
        }
    }
}

/// Starts a local callback server and returns the browser auth URL.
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
    let admission = Arc::new(LoginAdmission::default());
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
                    exit = wait_for_login_exit(&shutdown_notify, display_deadline, callback_result) => break exit,
                    Some(req) = incoming.recv() => {
                        let response = tokio::select! {
                            biased;
                            exit = wait_for_login_exit(&shutdown_notify, display_deadline, callback_result) => break exit,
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
                                let result = result.and_then(|()| completed_login(callback_result));
                                (response, Some(result), false)
                            }
                        };

                        let delivered = tokio::select! {
                            biased;
                            exit = wait_for_login_exit(&shutdown_notify, display_deadline, callback_result) => break exit,
                            result = req.send(response) => result,
                        };
                        if let Err(err) = delivered {
                            warn!("failed to send local login HTTP response: {err}");
                            // A committed login does not need to wait for /success
                            // when the local redirect could not be written.
                            if local_redirect {
                                break completed_login(callback_result);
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

fn completed_login(result: Option<LoginCallbackResult>) -> io::Result<LoginCallbackResult> {
    result.ok_or_else(|| io::Error::other(LOGIN_INCOMPLETE))
}

async fn wait_for_login_exit(
    shutdown: &tokio::sync::Notify,
    deadline: Option<Instant>,
    result: Option<LoginCallbackResult>,
) -> io::Result<LoginCallbackResult> {
    tokio::select! {
        biased;
        _ = shutdown.notified() => Err(io::Error::new(io::ErrorKind::Interrupted, "Login cancelled")),
        _ = wait_for_display_deadline(deadline) => completed_login(result),
    }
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

fn server_thread_panicked(err: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("login server thread panicked: {err:?}"))
}
