use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::string::String;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use codex_exec_server::HttpClient;
use codex_exec_server::ReqwestHttpClient;
use rmcp::transport::AuthError;
use rmcp::transport::AuthorizationManager;
use rmcp::transport::AuthorizationRequest;
use rmcp::transport::AuthorizationSession;
use rmcp::transport::auth::CredentialStore;
use rmcp::transport::auth::InMemoryCredentialStore;
use rmcp::transport::auth::OAuthClientConfig;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthState;
use sha2::Digest;
use sha2::Sha256;
use tiny_http::Response;
use tiny_http::Server;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::timeout_at;
use url::Url;

use crate::StoredOAuthTokens;
use crate::WrappedOAuthTokenResponse;
use crate::oauth::OAuthAuthorizationServer;
use crate::oauth::compute_expires_at_millis;
use crate::oauth_http_client::OAuthHttpClientAdapter;
use crate::oauth::save_oauth_login_tokens;
use crate::utils::build_default_headers;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;

struct OAuthHttpContext {
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    http_client: Arc<dyn HttpClient>,
}

// Coordinate actual listener ownership across plugin, app-server and CLI
// callers in this process. Kernel bind errors still handle external owners.
type FixedPortGate = tokio::sync::Mutex<()>;
type FixedPortLease = tokio::sync::OwnedMutexGuard<()>;

static FIXED_PORT_GATES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<u16, std::sync::Weak<FixedPortGate>>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

async fn acquire_fixed_port(port: u16) -> FixedPortLease {
    let gate = {
        let mut gates = FIXED_PORT_GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(&port).and_then(std::sync::Weak::upgrade) {
            gate
        } else {
            let gate = Arc::new(FixedPortGate::new(()));
            gates.insert(port, Arc::downgrade(&gate));
            gate
        }
    };
    gate.lock_owned().await
}

fn bind_callback_server(
    bind_addr: SocketAddr,
    fixed_port_lease: Option<FixedPortLease>,
    active: impl Fn() -> bool,
) -> Result<CallbackServerGuard> {
    const BIND_RETRY_DELAY: Duration = Duration::from_millis(10);
    const BIND_RETRIES: u8 = 10;
    for attempt in 0..=BIND_RETRIES {
        anyhow::ensure!(
            active(),
            "OAuth login stopped before the callback listener was bound"
        );
        match Server::http(bind_addr) {
            Ok(server) => {
                return Ok(CallbackServerGuard(Arc::new(CallbackServer {
                    server: Some(server),
                    _fixed_port_lease: fixed_port_lease,
                })));
            }
            // tiny_http wakes its accept thread in Drop but does not join it.
            // A successor holding the process lease can briefly race socket close.
            Err(error)
                if fixed_port_lease.is_some()
                    && attempt < BIND_RETRIES
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse) =>
            {
                std::thread::sleep(BIND_RETRY_DELAY);
            }
            Err(error) => return Err(anyhow!(error)),
        }
    }
    unreachable!("the last bind attempt cannot retry")
}

// The accept path and async flow share the same fixed-port and server owner.
struct CallbackServer {
    server: Option<Server>,
    _fixed_port_lease: Option<FixedPortLease>,
}

impl CallbackServer {
    fn inner(&self) -> &Server {
        self.server.as_ref().expect("callback server is live")
    }
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        let addr = self.inner().server_addr().to_ip();
        drop(self.server.take());
        // tiny_http connects to the bound address to wake its accept thread.
        // Wildcard bind addresses are not valid connect targets on every OS.
        if let Some(addr) = addr.filter(|addr| addr.ip().is_unspecified()) {
            let host = if addr.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            let _ = std::net::TcpStream::connect_timeout(
                &SocketAddr::new(host, addr.port()),
                Duration::from_millis(10),
            );
        }
    }
}

struct CallbackServerGuard(Arc<CallbackServer>);

impl Drop for CallbackServerGuard {
    fn drop(&mut self) {
        self.0.inner().unblock();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthProviderError {
    error: Option<String>,
    error_description: Option<String>,
}

impl OAuthProviderError {
    pub fn error_code(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn new(error: Option<String>, error_description: Option<String>) -> Self {
        Self {
            error,
            error_description,
        }
    }
}

impl std::fmt::Display for OAuthProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.error.as_deref(), self.error_description.as_deref()) {
            (Some(error), Some(error_description)) => {
                write!(f, "OAuth provider returned `{error}`: {error_description}")
            }
            (Some(error), None) => write!(f, "OAuth provider returned `{error}`"),
            (None, Some(error_description)) => write!(f, "OAuth error: {error_description}"),
            (None, None) => write!(f, "OAuth provider returned an error"),
        }
    }
}

impl std::error::Error for OAuthProviderError {}

#[allow(clippy::too_many_arguments)]
pub async fn perform_oauth_login(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
) -> Result<()> {
    perform_oauth_login_with_browser_output(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_headers,
        env_http_headers,
        scopes,
        oauth_client_id,
        oauth_resource,
        callback_port,
        callback_url,
        /*emit_browser_url*/ true,
        Arc::new(ReqwestHttpClient),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn perform_oauth_login_silent(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
) -> Result<()> {
    perform_oauth_login_with_browser_output(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_headers,
        env_http_headers,
        scopes,
        oauth_client_id,
        oauth_resource,
        callback_port,
        callback_url,
        /*emit_browser_url*/ false,
        Arc::new(ReqwestHttpClient),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn perform_oauth_login_silent_with_http_client(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
) -> Result<()> {
    perform_oauth_login_with_browser_output(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_headers,
        env_http_headers,
        scopes,
        oauth_client_id,
        oauth_resource,
        callback_port,
        callback_url,
        /*emit_browser_url*/ false,
        http_client,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn perform_oauth_login_with_browser_output(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    emit_browser_url: bool,
    http_client: Arc<dyn HttpClient>,
) -> Result<()> {
    let http_context = OAuthHttpContext {
        http_headers,
        env_http_headers,
        http_client,
    };
    OauthLoginFlow::new(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_context,
        scopes,
        oauth_client_id,
        oauth_resource,
        /*launch_browser*/ true,
        callback_port,
        callback_url,
        /*timeout_secs*/ None,
    )
    .await?
    .finish(emit_browser_url)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn perform_oauth_login_return_url(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    timeout_secs: Option<i64>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
) -> Result<OauthLoginHandle> {
    perform_oauth_login_return_url_with_http_client(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_headers,
        env_http_headers,
        scopes,
        oauth_client_id,
        oauth_resource,
        timeout_secs,
        callback_port,
        callback_url,
        Arc::new(ReqwestHttpClient),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn perform_oauth_login_return_url_with_http_client(
    codex_home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_client_id: Option<&str>,
    oauth_resource: Option<&str>,
    timeout_secs: Option<i64>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
) -> Result<OauthLoginHandle> {
    let http_context = OAuthHttpContext {
        http_headers,
        env_http_headers,
        http_client,
    };
    let flow = OauthLoginFlow::new(
        codex_home,
        server_name,
        server_url,
        store_mode,
        keyring_backend_kind,
        http_context,
        scopes,
        oauth_client_id,
        oauth_resource,
        /*launch_browser*/ false,
        callback_port,
        callback_url,
        timeout_secs,
    )
    .await?;

    let authorization_url = flow.authorization_url();
    let completion = flow.spawn();

    Ok(OauthLoginHandle::new(authorization_url, completion))
}

fn spawn_callback_server(
    server: Arc<CallbackServer>,
    tx: oneshot::Sender<CallbackResult>,
    expected_callback_path: String,
    expected_csrf_state: String,
    active: impl Fn() -> bool + Send + 'static,
) {
    tokio::task::spawn_blocking(move || {
        let server = server.inner();
        while active() {
            let Ok(request) = server.recv() else {
                break;
            };
            // An unblock sits behind any already queued requests.
            if !active() {
                break;
            }
            let path = request.url().to_string();
            match parse_oauth_callback(&path, &expected_callback_path) {
                CallbackOutcome::Success(callback) if callback.state == expected_csrf_state => {
                    let response = Response::from_string(
                        "Authentication complete. You may close this window.",
                    );
                    if let Err(err) = request.respond(response) {
                        eprintln!("Failed to respond to OAuth callback: {err}");
                    }
                    if tx.send(CallbackResult::Success(callback)).is_err() {
                        eprintln!("OAuth callback receiver closed");
                    }
                    break;
                }
                CallbackOutcome::Error { error, state } if state == expected_csrf_state => {
                    let response = Response::from_string(error.to_string()).with_status_code(400);
                    if let Err(err) = request.respond(response) {
                        eprintln!("Failed to respond to OAuth callback: {err}");
                    }
                    if tx.send(CallbackResult::Error(error)).is_err() {
                        eprintln!("OAuth callback receiver closed");
                    }
                    break;
                }
                CallbackOutcome::Success(_)
                | CallbackOutcome::Error { .. }
                | CallbackOutcome::Invalid => {
                    let response =
                        Response::from_string("Invalid OAuth callback").with_status_code(400);
                    if let Err(err) = request.respond(response) {
                        eprintln!("Failed to respond to OAuth callback: {err}");
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OauthCallbackResult {
    code: String,
    state: String,
    /// RFC 9207 authorization response issuer (`iss`), when the provider sent one.
    issuer: Option<String>,
}

#[derive(Debug)]
enum CallbackResult {
    Success(OauthCallbackResult),
    Error(OAuthProviderError),
}

#[derive(Debug, PartialEq, Eq)]
enum CallbackOutcome {
    Success(OauthCallbackResult),
    Error {
        error: OAuthProviderError,
        state: String,
    },
    Invalid,
}

fn parse_oauth_callback(path: &str, expected_callback_path: &str) -> CallbackOutcome {
    let Some((route, query)) = path.split_once('?') else {
        return CallbackOutcome::Invalid;
    };
    if route != expected_callback_path {
        return CallbackOutcome::Invalid;
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    let mut issuer = None;

    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "error" => &mut error,
            "error_description" => &mut error_description,
            "iss" => &mut issuer,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return CallbackOutcome::Invalid;
        }
    }
    if code.is_some() && (error.is_some() || error_description.is_some()) {
        return CallbackOutcome::Invalid;
    }

    if let (Some(code), Some(state)) = (code, state.clone()) {
        return CallbackOutcome::Success(OauthCallbackResult {
            code,
            state,
            issuer,
        });
    }

    if (error.is_some() || error_description.is_some())
        && let Some(state) = state
    {
        return CallbackOutcome::Error {
            error: OAuthProviderError::new(error, error_description),
            state,
        };
    }

    CallbackOutcome::Invalid
}

pub struct OauthLoginHandle {
    authorization_url: String,
    completion: oneshot::Receiver<Result<()>>,
}

impl OauthLoginHandle {
    fn new(authorization_url: String, completion: oneshot::Receiver<Result<()>>) -> Self {
        Self {
            authorization_url,
            completion,
        }
    }

    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    pub fn into_parts(self) -> (String, oneshot::Receiver<Result<()>>) {
        (self.authorization_url, self.completion)
    }

    pub async fn wait(self) -> Result<()> {
        self.completion
            .await
            .map_err(|err| anyhow!("OAuth login task was cancelled: {err}"))?
    }
}

struct OauthLoginFlow {
    auth_url: String,
    login_authority: crate::oauth::OAuthRequestAuthority,
    authorization_server: OAuthAuthorizationServer,
    oauth_resource: Option<String>,
    credential_store: InMemoryCredentialStore,
    expected_csrf_state: String,
    oauth_state: OAuthState,
    rx: oneshot::Receiver<CallbackResult>,
    lifetime: LoginLifetime,
    _guard: CallbackServerGuard,
    codex_home: PathBuf,
    server_name: String,
    server_url: String,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    launch_browser: bool,
}

/// Gives blocking authority transactions a pre-admission cancellation check.
struct LoginLifetime {
    deadline: Instant,
    active: Arc<AtomicBool>,
}

impl LoginLifetime {
    fn new(timeout_secs: Option<i64>) -> Result<Self> {
        const DEFAULT_OAUTH_TIMEOUT_SECS: i64 = 300;
        let timeout_secs = timeout_secs.unwrap_or(DEFAULT_OAUTH_TIMEOUT_SECS).max(1);
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(timeout_secs as u64))
            .context("OAuth login timeout is too large")?;
        Ok(Self {
            deadline,
            active: Arc::new(AtomicBool::new(true)),
        })
    }

    fn active_check(&self) -> impl Fn() -> bool + Send + 'static {
        let active = Arc::clone(&self.active);
        let deadline = self.deadline;
        move || active.load(Ordering::Acquire) && Instant::now() < deadline
    }
}

impl Drop for LoginLifetime {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

fn resolve_callback_port(
    callback_port: Option<u16>,
    callback_url: Option<&Url>,
) -> Result<Option<u16>> {
    if callback_port == Some(0) {
        bail!("invalid MCP OAuth callback port `0`: port must be between 1 and 65535");
    }

    // The built-in listener serves plain HTTP. HTTPS and non-loopback URLs
    // represent forwarding arrangements with independent public/local ports.
    let direct_port = callback_url
        .filter(|url| {
            url.scheme() == "http"
                && match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain(host)) => host == "localhost",
                    None => false,
                }
        })
        .and_then(Url::port_or_known_default);
    if direct_port == Some(0) {
        bail!("invalid MCP OAuth loopback callback URL port `0`");
    }
    // An explicitly configured local port is an override: a forwarding
    // process may also expose a distinct plain HTTP loopback port.
    Ok(callback_port.or(direct_port))
}

fn local_redirect_uri(server: &Server) -> Result<String> {
    let addr = server
        .server_addr()
        .to_ip()
        .context("MCP OAuth callback listener does not have an IP address")?;
    Ok(format!("http://{addr}/callback"))
}

fn callback_id_from_server_url(server_url: &str) -> Result<String> {
    let mut parsed =
        Url::parse(server_url).with_context(|| format!("invalid MCP server URL `{server_url}`"))?;
    parsed
        .host_str()
        .ok_or_else(|| anyhow!("MCP server URL `{server_url}` must include a host"))?;
    parsed.set_fragment(None);

    let digest = Sha256::digest(parsed.as_str().as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(&digest[..9]))
}

fn append_callback_id_to_redirect_uri(redirect_uri: &str, callback_id: &str) -> Result<String> {
    let mut parsed = Url::parse(redirect_uri)
        .with_context(|| format!("invalid redirect URI `{redirect_uri}`"))?;
    let path = parsed.path();
    let new_path = if path.ends_with('/') {
        format!("{path}{callback_id}")
    } else {
        format!("{path}/{callback_id}")
    };
    parsed.set_path(&new_path);
    Ok(parsed.to_string())
}

fn callback_path_from_redirect_uri(redirect_uri: &str) -> Result<String> {
    let parsed = Url::parse(redirect_uri)
        .with_context(|| format!("invalid redirect URI `{redirect_uri}`"))?;
    Ok(parsed.path().to_string())
}

fn callback_bind_host(callback_url: Option<&Url>) -> IpAddr {
    match callback_url.and_then(Url::host) {
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => IpAddr::V6(ip),
        Some(url::Host::Ipv6(_)) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => IpAddr::V4(ip),
        Some(url::Host::Domain("localhost")) | None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

impl OauthLoginFlow {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        codex_home: &Path,
        server_name: &str,
        server_url: &str,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        http_context: OAuthHttpContext,
        scopes: &[String],
        oauth_client_id: Option<&str>,
        oauth_resource: Option<&str>,
        launch_browser: bool,
        callback_port: Option<u16>,
        callback_url: Option<&str>,
        timeout_secs: Option<i64>,
    ) -> Result<Self> {
        let lifetime = LoginLifetime::new(timeout_secs)?;
        timeout_at(lifetime.deadline, async move {
            let callback_url = callback_url
                .map(|url| {
                    Url::parse(url).with_context(|| format!("invalid MCP OAuth callback URL `{url}`"))
                })
                .transpose()?;
            let bind_host = callback_bind_host(callback_url.as_ref());
            let callback_port = resolve_callback_port(callback_port, callback_url.as_ref())?;
            let fixed_port_lease = match callback_port {
                Some(port) => Some(acquire_fixed_port(port).await),
                None => None,
            };
            let login_authority = crate::oauth::begin_oauth_login(
                codex_home,
                server_name,
                server_url,
                lifetime.active_check(),
            )
            .await?;

            let bind_addr = SocketAddr::new(bind_host, callback_port.unwrap_or(0));
            let active = lifetime.active_check();
            let guard = tokio::task::spawn_blocking(move || {
                bind_callback_server(bind_addr, fixed_port_lease, active)
            })
            .await??;
            let server = &guard.0;

            let redirect_uri = match callback_url {
                Some(url) => url.to_string(),
                None => local_redirect_uri(server.inner())?,
            };
            let callback_id = callback_id_from_server_url(server_url)?;
            let redirect_uri = append_callback_id_to_redirect_uri(&redirect_uri, &callback_id)?;
            let callback_path = callback_path_from_redirect_uri(&redirect_uri)?;

            let (tx, rx) = oneshot::channel();

            let OAuthHttpContext {
                http_headers,
                env_http_headers,
                http_client,
            } = http_context;
            let default_headers = build_default_headers(http_headers, env_http_headers)?;
            let oauth_resource = oauth_resource.map(str::trim).filter(|value| !value.is_empty());
            let credential_store = InMemoryCredentialStore::new();
            let oauth_http_client = Arc::new(
                OAuthHttpClientAdapter::new(http_client, server_url, default_headers)
                    .map_err(anyhow::Error::from_boxed)?
                    .with_authority(login_authority.clone())
                    .with_resource_override(oauth_resource),
            );

            let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
            let (oauth_state, authorization_server) = start_authorization(
                server_url,
                oauth_http_client,
                &scope_refs,
                &redirect_uri,
                oauth_client_id,
                credential_store.clone(),
            )
            .await?;
            let auth_url = authorization_url_with_resource(
                oauth_state.get_authorization_url().await?,
                oauth_resource,
            )?;
            let expected_csrf_state = Url::parse(&auth_url)
                .context("OAuth authorization URL was invalid")?
                .query_pairs()
                .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
                .ok_or_else(|| anyhow!("OAuth authorization URL did not include CSRF state"))?;
            anyhow::ensure!((lifetime.active_check())(), "timed out preparing OAuth login");
            spawn_callback_server(
                Arc::clone(server),
                tx,
                callback_path,
                expected_csrf_state.clone(),
                lifetime.active_check(),
            );

            Ok(Self {
                auth_url,
                login_authority,
                authorization_server,
                oauth_resource: oauth_resource.map(str::to_owned),
                credential_store,
                expected_csrf_state,
                oauth_state,
                rx,
                lifetime,
                _guard: guard,
                codex_home: codex_home.to_path_buf(),
                server_name: server_name.to_string(),
                server_url: server_url.to_string(),
                store_mode,
                keyring_backend_kind,
                launch_browser,
            })
        })
        .await
        .context("timed out preparing OAuth login")?
    }

    fn authorization_url(&self) -> String {
        self.auth_url.clone()
    }

    async fn finish(mut self, emit_browser_url: bool) -> Result<()> {
        let deadline = self.lifetime.deadline;
        if self.launch_browser {
            let server_name = &self.server_name;
            let auth_url = &self.auth_url;
            if emit_browser_url {
                println!(
                    "Authorize `{server_name}` by opening this URL in your browser:\n{auth_url}\n"
                );
            }

            let browser_url = auth_url.clone();
            let active = self.lifetime.active_check();
            let opened = timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || {
                    active() && webbrowser::open(&browser_url).is_ok()
                }),
            )
            .await
            .context("timed out opening the OAuth authorization URL")?;
            if !matches!(opened, Ok(true)) {
                if !emit_browser_url {
                    eprintln!(
                        "Authorize `{server_name}` by opening this URL in your browser:\n{auth_url}\n"
                    );
                }
                eprintln!("(Browser launch failed; please copy the URL above manually.)");
            }
        }

        let callback = timeout_at(deadline, &mut self.rx)
            .await
            .context("timed out waiting for OAuth callback")?
            .context("OAuth callback was cancelled")?;
        let OauthCallbackResult {
            code,
            state: csrf_state,
            issuer,
        } = match callback {
            CallbackResult::Success(callback) => callback,
            CallbackResult::Error(error) => return Err(anyhow!(error)),
        };

        if csrf_state != self.expected_csrf_state {
            bail!("OAuth callback state did not match the authorization request");
        }

        let stored = timeout_at(deadline, async {
            self.oauth_state
                .handle_callback_with_issuer(&code, &csrf_state, issuer.as_deref())
                .await
                .context("failed to handle OAuth callback")?;
            self.credential_store
                .load()
                .await
                .context("failed to retrieve OAuth credentials")?
                .context("OAuth provider did not return credentials")
        })
        .await
        .context("timed out exchanging the OAuth callback for credentials")??;
        let credentials = stored.token_response.context("OAuth provider did not return credentials")?;
        let expires_at = compute_expires_at_millis(&credentials, stored.token_received_at);
        let stored = StoredOAuthTokens {
            server_name: self.server_name.clone(),
            url: self.server_url.clone(),
            client_id: stored.client_id,
            token_response: WrappedOAuthTokenResponse(credentials),
            expires_at,
            token_received_at: stored.token_received_at,
            authorization_server: Some(self.authorization_server.clone()),
            oauth_resource: self.oauth_resource.clone(),
        };
        let codex_home = self.codex_home.clone();
        let server_name = self.server_name.clone();
        let store_mode = self.store_mode;
        let keyring_backend_kind = self.keyring_backend_kind;
        let login_authority = self.login_authority.clone();
        let active = self.lifetime.active_check();
        // The transaction checks the deadline/cancellation at admission. Once
        // admitted, the blocking owner finishes even if this wait is dropped.
        let write = tokio::task::spawn_blocking(move || {
            save_oauth_login_tokens(
                &codex_home,
                &server_name,
                &stored,
                store_mode,
                keyring_backend_kind,
                &login_authority,
                active,
            )
        });
        timeout_at(deadline, write)
            .await
            .context(
                "timed out waiting for OAuth credential persistence; an admitted write may still complete",
            )??
    }

    fn spawn(self) -> oneshot::Receiver<Result<()>> {
        let server_name_for_logging = self.server_name.clone();
        let (mut tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = tx.closed() => return,
                result = self.finish(/*emit_browser_url*/ false) => result,
            };

            if let Err(err) = &result {
                eprintln!(
                    "Failed to complete OAuth login for '{server_name_for_logging}': {err:#}"
                );
            }

            let _ = tx.send(result);
        });

        rx
    }
}

async fn start_authorization(
    server_url: &str,
    http_client: Arc<dyn OAuthHttpClient>,
    scopes: &[&str],
    redirect_uri: &str,
    oauth_client_id: Option<&str>,
    credential_store: InMemoryCredentialStore,
) -> Result<(OAuthState, OAuthAuthorizationServer)> {
    let mut auth_manager =
        AuthorizationManager::new_with_oauth_http_client(server_url, http_client).await?;
    // Keep accepting authorization-server metadata that omits `issuer`, as rmcp 1.x did.
    auth_manager.set_allow_missing_issuer(true);
    let resolution = auth_manager.resolve_metadata().await?;
    // rmcp 3 synthesizes legacy endpoints when nothing is discovered; keep requiring
    // published metadata, matching the status discovery that offers this login.
    if !resolution.source.is_discovered() {
        return Err(AuthError::NoAuthorizationSupport.into());
    }
    let authorization_server = OAuthAuthorizationServer::from_metadata(&resolution.metadata);
    auth_manager.set_metadata(resolution.metadata);
    auth_manager.set_credential_store(credential_store);

    let Some(oauth_client_id) = oauth_client_id.filter(|client_id| !client_id.trim().is_empty())
    else {
        let request = AuthorizationRequest::new(redirect_uri)
            .with_scopes(scopes.iter().copied())
            .with_client_name("Codex");
        let session = AuthorizationSession::new(auth_manager, request)
            .await
            .map_err(|(_, error)| error)?;
        return Ok((OAuthState::Session(session), authorization_server));
    };

    auth_manager.configure_client(
        OAuthClientConfig::new(oauth_client_id, redirect_uri)
            .with_scopes(scopes.iter().map(|scope| (*scope).to_string()).collect()),
    )?;
    let auth_url = auth_manager.get_authorization_url(scopes).await?;

    Ok((
        OAuthState::Session(
            AuthorizationSession::for_scope_upgrade(auth_manager, auth_url, redirect_uri),
        ),
        authorization_server,
    ))
}

fn authorization_url_with_resource(url: String, resource: Option<&str>) -> Result<String> {
    let Some(resource) = resource else {
        return Ok(url);
    };
    let mut url = Url::parse(&url).context("OAuth authorization URL was invalid")?;
    let params = url.query_pairs().into_owned()
        .filter(|(key, _)| key != "resource")
        .collect::<Vec<_>>();
    url.query_pairs_mut().clear().extend_pairs(params).append_pair("resource", resource);
    Ok(url.to_string())
}
