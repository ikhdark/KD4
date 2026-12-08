use codex_http_client::RetryAfter;
use codex_http_client::RouteAwareClientPool as HttpClient;
use codex_http_client::RouteAwareRequestError;
use codex_http_client::is_permanent_connection_error;
use http::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use serde::de;
use serde::de::Deserializer;
use std::io;
use std::time::Duration;
use tokio::time::Instant;

use crate::auth_body::BoundedAuthBodyError;
use crate::auth_body::DEVICE_AUTH_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::default_client::create_raw_auth_client_pool;
use crate::pkce::PkceCodes;
use crate::server::ServerOptions;
use crate::server::normalize_login_options;

const ANSI_BLUE: &str = "\x1b[94m";
const ANSI_GRAY: &str = "\x1b[90m";
const ANSI_RESET: &str = "\x1b[0m";

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const MAX_DEVICE_CODE_LIFETIME: Duration = Duration::from_secs(15 * 60);
const POLL_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TRANSIENT_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct DeviceCode {
    pub verification_url: String,
    pub user_code: String,
    device_auth_id: String,
    interval: Duration,
    deadline: Instant,
    prepared: std::sync::Arc<crate::auth::PreparedAuthCommit>,
    options: ServerOptions,
}

impl std::fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceCode")
            .field("interval", &self.interval)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct UserCodeResp {
    device_auth_id: String,
    #[serde(alias = "user_code", alias = "usercode")]
    user_code: String,
    #[serde(
        default = "default_poll_interval",
        deserialize_with = "deserialize_interval"
    )]
    interval: Duration,
    // Only use expiry advice we recognize; older and custom issuers may omit it.
    #[serde(default)]
    expires_in: serde_json::Value,
}

#[derive(Serialize)]
struct UserCodeReq {
    client_id: String,
}

#[derive(Serialize)]
struct TokenPollReq {
    device_auth_id: String,
    user_code: String,
}

fn default_poll_interval() -> Duration {
    DEFAULT_POLL_INTERVAL
}

fn parse_seconds(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(string) => string.trim().parse().ok(),
        _ => None,
    }
}

fn deserialize_interval<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let seconds = parse_seconds(&value)
        .ok_or_else(|| de::Error::custom("device poll interval must be a nonnegative integer"))?;
    Ok(if seconds == 0 {
        DEFAULT_POLL_INTERVAL
    } else {
        Duration::from_secs(seconds)
    })
}

#[derive(Deserialize)]
struct CodeSuccessResp {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

/// Request the user code and polling interval.
async fn request_user_code(
    client: &HttpClient,
    auth_base_url: &str,
    client_id: &str,
) -> std::io::Result<UserCodeResp> {
    // The serialized account owner must not wait forever for a server that
    // accepts a connection but never finishes headers or its JSON body.
    tokio::time::timeout(Duration::from_secs(30), async {
    let url = format!("{auth_base_url}/deviceauth/usercode");
    let body = serde_json::to_string(&UserCodeReq {
        client_id: client_id.to_string(),
    })
    .map_err(std::io::Error::other)?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(std::io::Error::other)?;

    if !resp.status().is_success() {
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "device code login is not enabled for this Codex server. Use the browser login or verify the server URL.",
            ));
        }

        return Err(std::io::Error::other(format!(
            "device code request failed with status {status}"
        )));
    }

    let resp = bounded_auth_response(resp, "device user-code", DEVICE_AUTH_BODY_LIMIT)
        .await
        .map_err(io::Error::other)?;
    let body = resp.text().await.map_err(io::Error::other)?;
    serde_json::from_str(&body).map_err(std::io::Error::other)
    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "device code request timed out after 30 seconds"))?
}

enum PollOutcome {
    Authorized(CodeSuccessResp),
    Pending(Option<RetryAfter>),
    Transient(Option<RetryAfter>),
}

async fn poll_token_attempt(
    client: &HttpClient,
    url: &str,
    body: &str,
    deadline: Instant,
) -> io::Result<PollOutcome> {
    let resp = match client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body.to_owned())
        .deadline(deadline)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(RouteAwareRequestError::Timeout) => return Ok(PollOutcome::Transient(None)),
        Err(RouteAwareRequestError::Request(error))
            if (error.is_timeout() || error.is_connect() || error.is_request())
                && !is_permanent_connection_error(&error) =>
        {
            return Ok(PollOutcome::Transient(None));
        }
        Err(error) => return Err(io::Error::other(error)),
    };

    let status = resp.status();
    if status.is_success() {
        // Retry interrupted body reads, but not oversized or invalid JSON.
        let resp = match bounded_auth_response(resp, "device poll", DEVICE_AUTH_BODY_LIMIT).await {
            Ok(resp) => resp,
            Err(BoundedAuthBodyError::Read(error)) if !is_permanent_connection_error(&error) => {
                return Ok(PollOutcome::Transient(None));
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        return resp
            .json()
            .await
            .map(PollOutcome::Authorized)
            .map_err(io::Error::other);
    }

    let retry_after = || RetryAfter::from_headers(resp.headers());
    match status {
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Ok(PollOutcome::Pending(retry_after())),
        StatusCode::REQUEST_TIMEOUT
        | StatusCode::TOO_MANY_REQUESTS
        | StatusCode::INTERNAL_SERVER_ERROR
        | StatusCode::BAD_GATEWAY
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT => Ok(PollOutcome::Transient(retry_after())),
        _ => Err(io::Error::other(format!(
            "device auth failed with status {status}"
        ))),
    }
}

fn device_code_expired() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "device auth code expired")
}

/// Poll the repeatable status endpoint without extending the acquired code's lifetime.
async fn poll_for_token(
    client: &HttpClient,
    auth_base_url: &str,
    device_code: &DeviceCode,
) -> io::Result<CodeSuccessResp> {
    let url = format!("{auth_base_url}/deviceauth/token");
    let body = serde_json::to_string(&TokenPollReq {
        device_auth_id: device_code.device_auth_id.clone(),
        user_code: device_code.user_code.clone(),
    })
    .map_err(io::Error::other)?;
    let deadline = device_code.deadline;
    let interval = device_code.interval;
    let backoff_limit = interval.max(MAX_TRANSIENT_BACKOFF);
    let mut backoff = interval;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(device_code_expired());
        }

        let attempt_deadline = deadline.min(now + POLL_ATTEMPT_TIMEOUT);
        // The route client bounds the send; the outer timer also bounds body consumption.
        let attempt = tokio::time::timeout_at(
            attempt_deadline,
            poll_token_attempt(client, &url, &body, attempt_deadline),
        )
        .await;
        // A ready future can win over the timer at the cutoff.
        let now = Instant::now();
        if now >= deadline {
            return Err(device_code_expired());
        }
        let outcome = attempt.unwrap_or(Ok(PollOutcome::Transient(None)))?;
        let (delay, retry_after) = match outcome {
            PollOutcome::Authorized(code) => return Ok(code),
            PollOutcome::Pending(retry_after) => {
                backoff = interval;
                (interval, retry_after)
            }
            PollOutcome::Transient(retry_after) => {
                backoff = backoff.saturating_mul(2).min(backoff_limit);
                (backoff, retry_after)
            }
        };
        let local_retry = now + delay.min(deadline.saturating_duration_since(now));
        let retry_at = retry_after.map_or(local_retry, |advice| local_retry.max(advice.deadline()));
        tokio::time::sleep_until(retry_at.min(deadline)).await;
    }
}

fn device_code_prompt(verification_url: &str, code: &str, remaining: Duration) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
    let (amount, unit) = if seconds > 0 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    let plural = if amount == 1 { "" } else { "s" };
    format!(
        "\nWelcome to Codex [v{ANSI_GRAY}{version}{ANSI_RESET}]\n{ANSI_GRAY}OpenAI's command-line coding agent{ANSI_RESET}\n\
\nFollow these steps to sign in with ChatGPT using device code authorization:\n\
\n1. Open this link in your browser and sign in to your account\n   {ANSI_BLUE}{verification_url}{ANSI_RESET}\n\
\n2. Enter this one-time code {ANSI_GRAY}(expires in {amount} {unit}{plural}){ANSI_RESET}\n   {ANSI_BLUE}{code}{ANSI_RESET}\n\
\n{ANSI_GRAY}Continue only if you started this login in Codex. If a website or another person gave you this code, cancel.{ANSI_RESET}\n",
    )
}

fn print_device_code_prompt(device_code: &DeviceCode) {
    let prompt = device_code_prompt(
        &device_code.verification_url,
        &device_code.user_code,
        device_code.deadline.saturating_duration_since(Instant::now()),
    );
    println!("{prompt}");
}

pub async fn request_device_code(opts: &ServerOptions) -> std::io::Result<DeviceCode> {
    let mut opts = opts.clone();
    normalize_login_options(&mut opts)?;
    let (opts, prepared) = tokio::task::spawn_blocking(move || {
        let prepared = crate::auth::PreparedAuthCommit::new(
            &opts.codex_home,
            opts.cli_auth_credentials_store_mode,
            opts.auth_keyring_backend_kind,
        )?;
        Ok::<_, io::Error>((opts, std::sync::Arc::new(prepared)))
    })
    .await
    .map_err(io::Error::other)??;
    let base_url = opts.issuer.trim_end_matches('/');
    let client = create_raw_auth_client_pool(&opts.auth_route_config);
    let api_base_url = format!("{base_url}/api/accounts");
    let uc = request_user_code(&client, &api_base_url, &opts.client_id).await?;
    let acquired_at = Instant::now();
    let lifetime = parse_seconds(&uc.expires_in)
        .map(Duration::from_secs)
        .unwrap_or(MAX_DEVICE_CODE_LIFETIME)
        .min(MAX_DEVICE_CODE_LIFETIME);
    if lifetime.is_zero() {
        return Err(device_code_expired());
    }
    let deadline = acquired_at + lifetime;

    Ok(DeviceCode {
        verification_url: format!("{base_url}/codex/device"),
        user_code: uc.user_code,
        device_auth_id: uc.device_auth_id,
        interval: uc.interval,
        deadline,
        prepared,
        options: opts,
    })
}

/// Exchanged credentials awaiting the caller's admission to persist them.
pub struct PendingDeviceCodeLogin {
    opts: ServerOptions,
    tokens: crate::server::ExchangedTokens,
    prepared: std::sync::Arc<crate::auth::PreparedAuthCommit>,
}

impl PendingDeviceCodeLogin {
    pub async fn persist(self) -> std::io::Result<()> {
        crate::server::persist_tokens_async(
            &self.opts,
            self.tokens.id_token,
            self.tokens.access_token,
            self.tokens.refresh_token,
            self.prepared,
            None,
        )
        .await
    }
}

pub async fn complete_device_code_login(
    opts: ServerOptions,
    device_code: DeviceCode,
) -> std::io::Result<()> {
    prepare_device_code_login(opts, device_code)
        .await?
        .persist()
        .await
}

pub async fn prepare_device_code_login(
    mut opts: ServerOptions,
    device_code: DeviceCode,
) -> std::io::Result<PendingDeviceCodeLogin> {
    normalize_login_options(&mut opts)?;
    let acquired = &device_code.options;
    if opts.codex_home != acquired.codex_home
        || opts.issuer != acquired.issuer
        || opts.client_id != acquired.client_id
        || opts.forced_chatgpt_workspace_id != acquired.forced_chatgpt_workspace_id
        || opts.cli_auth_credentials_store_mode != acquired.cli_auth_credentials_store_mode
        || opts.auth_keyring_backend_kind != acquired.auth_keyring_backend_kind
        || opts.auth_route_config != acquired.auth_route_config
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "device login options changed; request a new device code",
        ));
    }
    let opts = acquired;
    let base_url = opts.issuer.trim_end_matches('/');
    let client = create_raw_auth_client_pool(&opts.auth_route_config);
    let api_base_url = format!("{base_url}/api/accounts");

    let code_resp = poll_for_token(&client, &api_base_url, &device_code).await?;

    let pkce = PkceCodes {
        code_verifier: code_resp.code_verifier,
        code_challenge: code_resp.code_challenge,
    };
    let redirect_uri = format!("{base_url}/deviceauth/callback");

    let tokens = crate::server::exchange_code_for_tokens(
        base_url,
        &opts.client_id,
        &redirect_uri,
        &pkce,
        &code_resp.authorization_code,
        &opts.auth_route_config,
    )
    .await
    .map_err(|err| std::io::Error::other(format!("device code exchange failed: {err}")))?;

    if let Err(message) = crate::server::ensure_workspace_allowed(
        opts.forced_chatgpt_workspace_id.as_deref(),
        &tokens.id_token,
    ) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }

    Ok(PendingDeviceCodeLogin {
        opts: device_code.options,
        tokens,
        prepared: device_code.prepared,
    })
}

pub async fn run_device_code_login(opts: ServerOptions) -> std::io::Result<()> {
    let device_code = request_device_code(&opts).await?;
    print_device_code_prompt(&device_code);
    complete_device_code_login(opts, device_code).await
}

