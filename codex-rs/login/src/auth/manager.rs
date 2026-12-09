use chrono::Utc;
use http::StatusCode;
use serde::Serialize;
use std::fmt::Debug;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tracing::instrument;

use codex_protocol::auth::AuthMode;

use super::revoke::revoke_auth_tokens;
pub use crate::auth::storage::AuthDotJson;
pub use crate::auth::storage::AuthFileSizeError;
pub use crate::auth::storage::OAuthContext;
use crate::auth::storage::AuthStorage;
use crate::auth::storage::create_auth_storage;
use crate::auth::storage::same_managed_oauth_predecessor;
use crate::auth::util::try_parse_error_message;
use crate::auth_body::BoundedAuthBodyError;
use crate::auth_body::OAUTH_ERROR_BODY_LIMIT;
use crate::auth_body::OAUTH_TOKEN_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::outbound_proxy::AuthRouteConfig;
use crate::token_data::IdTokenInfo;
use crate::token_data::TokenData;
use crate::token_data::parse_chatgpt_jwt_claims;
use crate::token_data::parse_jwt_expiration;
use crate::token_data::validate_chatgpt_tokens;
use codex_config::ManagedAuthPolicy;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::auth::RefreshTokenFailedError;
use codex_protocol::auth::RefreshTokenFailedReason;
use serde_json::Value;
use thiserror::Error;

/// The signed-in ChatGPT account: the only authentication source. Its OAuth
/// tokens persist in `CODEX_HOME/auth.json` and are renewed at the issuer that
/// granted them. Requests carry the access token as a bearer credential and
/// the account id as `ChatGPT-Account-ID`.
#[derive(Debug, Clone)]
pub struct CodexAuth {
    state: ChatgptAuthState,
    storage: Arc<AuthStorage>,
}

#[derive(Debug, Clone)]
struct ChatgptAuthState {
    auth_dot_json: Arc<Mutex<Arc<AuthDotJson>>>,
    // Refresh constructs a new state, so the expiry is stable per snapshot.
    access_expiration: Arc<OnceLock<Result<Option<chrono::DateTime<Utc>>, crate::token_data::IdTokenInfoError>>>,
}

impl ChatgptAuthState {
    fn new(auth: AuthDotJson) -> Self {
        Self {
            auth_dot_json: Arc::new(Mutex::new(Arc::new(auth))),
            access_expiration: Arc::new(OnceLock::new()),
        }
    }

    fn snapshot(&self) -> Arc<AuthDotJson> {
        #[expect(clippy::unwrap_used)]
        Arc::clone(&self.auth_dot_json.lock().unwrap())
    }
}

const CHATGPT_TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
const MANAGED_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(1);
const TOKEN_REFRESH_INTERVAL: i64 = 8;
const CHATGPT_ACCESS_TOKEN_REFRESH_WINDOW_MINUTES: i64 = 5;

const REFRESH_TOKEN_EXPIRED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.";
const REFRESH_TOKEN_REUSED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.";
const REFRESH_TOKEN_INVALIDATED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.";
const REFRESH_TOKEN_UNKNOWN_MESSAGE: &str =
    "Your access token could not be refreshed. Please log out and sign in again.";
const REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE: &str = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.";
const REFRESH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub(super) const REVOKE_TOKEN_URL: &str = "https://auth.openai.com/oauth/revoke";
pub const REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR: &str = "CODEX_REFRESH_TOKEN_URL_OVERRIDE";
pub const REVOKE_TOKEN_URL_OVERRIDE_ENV_VAR: &str = "CODEX_REVOKE_TOKEN_URL_OVERRIDE";

#[derive(Debug, Error)]
pub enum RefreshTokenError {
    #[error("{0}")]
    Permanent(#[from] RefreshTokenFailedError),
    #[error(transparent)]
    Transient(#[from] std::io::Error),
}

fn permanent_auth_error(message: impl Into<String>) -> RefreshTokenError {
    RefreshTokenError::Permanent(RefreshTokenFailedError::new(
        RefreshTokenFailedReason::Other,
        message,
    ))
}

impl RefreshTokenError {
    pub fn failed_reason(&self) -> Option<RefreshTokenFailedReason> {
        match self {
            Self::Permanent(error) => Some(error.reason),
            Self::Transient(_) => None,
        }
    }
}

impl From<RefreshTokenError> for std::io::Error {
    fn from(err: RefreshTokenError) -> Self {
        match err {
            RefreshTokenError::Permanent(failed) => std::io::Error::other(failed),
            RefreshTokenError::Transient(inner) => inner,
        }
    }
}

impl CodexAuth {
    fn from_auth_dot_json(
        auth_dot_json: AuthDotJson,
        storage: Arc<AuthStorage>,
    ) -> std::io::Result<Self> {
        let tokens = auth_dot_json.tokens.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ChatGPT credentials are missing token data",
            )
        })?;
        validate_chatgpt_tokens(&tokens.access_token, Some(tokens.refresh_token.as_str()))?;
        if let Some(context) = &auth_dot_json.oauth_context {
            context.endpoint("/oauth/token")?;
        }
        // Refresh owns a route-aware pool; a client built while loading cached
        // credentials was never used by that request or any other auth consumer.
        Ok(Self {
            state: ChatgptAuthState::new(auth_dot_json),
            storage,
        })
    }

    /// Loads the signed-in account from `CODEX_HOME/auth.json`, if any.
    pub async fn from_auth_storage(codex_home: &Path) -> std::io::Result<Option<Self>> {
        load_auth(codex_home, /*allow_chatgpt_login*/ true).await
    }

    /// Returns the backend auth mode.
    pub fn auth_mode(&self) -> AuthMode {
        AuthMode::Chatgpt
    }

    /// Returns `Err` if the stored token data is unavailable.
    pub fn get_token_data(&self) -> Result<TokenData, std::io::Error> {
        self.get_current_token_data()
            .ok_or_else(|| std::io::Error::other("Token data is not available."))
    }

    /// Returns the token string used for bearer authentication.
    pub fn get_token(&self) -> Result<String, std::io::Error> {
        self.get_token_data().map(|tokens| tokens.access_token)
    }

    /// Returns `None` if the credentials do not expose an account id.
    pub fn get_account_id(&self) -> Option<String> {
        self.with_current_token_data(|t| t.account_id.clone()).flatten()
    }

    /// Local credential lifecycle, stable across refresh but not replacement login.
    pub fn lifecycle_id(&self) -> Option<String> {
        self.storage.lifecycle_id()
    }

    /// Returns false if the credentials omit the FedRAMP claim.
    pub fn is_fedramp_account(&self) -> bool {
        self.with_current_token_data(|t| t.id_token.is_fedramp_account())
            .unwrap_or(false)
    }

    /// Returns `None` if the credentials do not expose an account email.
    pub fn get_account_email(&self) -> Option<String> {
        self.with_current_token_data(|t| t.id_token.email.clone()).flatten()
    }

    /// Returns `None` if the credentials do not expose a ChatGPT user id.
    pub fn get_chatgpt_user_id(&self) -> Option<String> {
        self.with_current_token_data(|t| t.id_token.chatgpt_user_id.clone())
            .flatten()
    }

    /// Account-facing plan classification derived from the current auth.
    /// Returns a high-level `AccountPlanType` (e.g., Free/Plus/Pro/Team/…)
    /// for UI or product decisions based on the user's subscription.
    pub fn account_plan_type(&self) -> Option<AccountPlanType> {
        self.with_current_token_data(|t| {
            t.id_token
                .chatgpt_plan_type
                .clone()
                .map(AccountPlanType::from)
                .unwrap_or(AccountPlanType::Unknown)
        })
    }

    pub fn is_workspace_account(&self) -> bool {
        self.account_plan_type()
            .is_some_and(AccountPlanType::is_workspace_account)
    }

    fn current_auth_json(&self) -> AuthDotJson {
        self.state.snapshot().as_ref().clone()
    }

    fn with_current_token_data<T>(&self, read: impl FnOnce(&TokenData) -> T) -> Option<T> {
        self.state.snapshot().tokens.as_ref().map(read)
    }

    /// Returns `None` if the stored token data is unavailable.
    fn get_current_token_data(&self) -> Option<TokenData> {
        self.with_current_token_data(Clone::clone)
    }

    fn storage(&self) -> &Arc<AuthStorage> {
        &self.storage
    }
}

/// Delete the auth.json file inside `codex_home` if it exists. Returns `Ok(true)`
/// if a file was removed, `Ok(false)` if no auth file was present.
pub fn logout(codex_home: &Path) -> std::io::Result<bool> {
    create_auth_storage(codex_home.to_path_buf()).delete()
}

pub async fn logout_with_revoke(
    codex_home: &Path,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<bool> {
    let snapshot = PreparedAuthLogout::capture_async(codex_home).await?;
    if let Err(err) = revoke_auth_tokens(snapshot.auth(), auth_route_config).await {
        tracing::warn!("failed to revoke auth tokens during logout: {err}");
    }
    let (removed, changed) = tokio::task::spawn_blocking(move || snapshot.retire())
        .await
        .map_err(std::io::Error::other)??;
    if changed {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "authentication changed during logout; newer credentials were not deleted",
        ));
    }
    Ok(removed)
}

/// Keeps credentials and lifecycle from the same locked read. The storage
/// owner fences retirement; no lock crosses revocation I/O.
struct PreparedAuthLogout {
    storage: Arc<AuthStorage>,
    auth: Option<AuthDotJson>,
}

impl PreparedAuthLogout {
    async fn capture_async(codex_home: &Path) -> std::io::Result<Self> {
        let home = codex_home.to_path_buf();
        tokio::task::spawn_blocking(move || Self::capture(&home))
            .await
            .map_err(std::io::Error::other)?
    }

    fn capture(codex_home: &Path) -> std::io::Result<Self> {
        let storage = create_auth_storage(codex_home.to_path_buf());
        let auth = storage.load()?;
        Ok(Self { storage, auth })
    }

    fn auth(&self) -> Option<&AuthDotJson> {
        self.auth.as_ref()
    }

    fn lifecycle(&self) -> Option<String> {
        self.storage.lifecycle_id()
    }

    fn retire(&self) -> std::io::Result<(bool, bool)> {
        let started = tracing::enabled!(target: "codex_login::desktop_benchmark", tracing::Level::DEBUG)
            .then(Instant::now);
        let mut removed = false;
        let mut changed = false;
        match self.storage.delete_if_lifecycle_unchanged() {
            Ok(value) => removed = value,
            // Replacement logins, even with identical credentials, belong
            // to a newer lifecycle and must survive this logout.
            Err(err) if crate::auth::storage::is_auth_changed(&err) => changed = true,
            Err(err) => return Err(err),
        }
        if let Some(started) = started {
            tracing::debug!(target: "codex_login::desktop_benchmark",
                kdr_desktop_event = "credential_retirement",
                removed, changed, elapsed_us = started.elapsed().as_micros() as u64);
        }
        Ok((removed, changed))
    }
}

/// A stored credential rejected by the active login policy. This is a decision
/// about the stored identity, not a transient load failure, so reloads log out
/// instead of keeping the cached identity. Typed because `PermissionDenied`
/// alone can also be a transient Windows sharing or rename failure.
#[derive(Debug)]
struct AuthPolicyDenied(String);

impl std::fmt::Display for AuthPolicyDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthPolicyDenied {}

fn is_auth_policy_denial(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<AuthPolicyDenied>())
}

/// Persist the provided auth payload to `CODEX_HOME/auth.json`.
#[derive(Debug)]
pub(crate) struct PreparedAuthCommit {
    storage: Arc<AuthStorage>,
}

impl PreparedAuthCommit {
    pub(crate) fn new(home: &Path) -> std::io::Result<Self> {
        let storage = create_auth_storage(home.to_path_buf());
        // Explicit login must be able to replace malformed old credential data.
        // Capture authority generation without interpreting the old secret.
        storage.prepare_replacement()?;
        Ok(Self { storage })
    }

    pub(crate) fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.storage.replace_if_unchanged(auth)
    }
}

pub fn save_auth(codex_home: &Path, auth: &AuthDotJson) -> std::io::Result<()> {
    create_auth_storage(codex_home.to_path_buf()).save(auth)
}

/// Load the raw stored auth payload.
///
/// Returns `None` when no credentials are stored. Prefer `AuthManager` for
/// ordinary production reads; this helper is for diagnostics and write-side
/// maintenance that must inspect the exact payload in storage.
pub fn load_auth_dot_json(codex_home: &Path) -> std::io::Result<Option<AuthDotJson>> {
    create_auth_storage(codex_home.to_path_buf()).load()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfig {
    pub codex_home: PathBuf,
    pub chatgpt_base_url: Option<String>,
    /// Loopback endpoint serving the Codex Responses contract; credentials go
    /// only to this endpoint or to the ChatGPT Codex service.
    pub openai_base_url: Option<String>,
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,
    pub managed_auth_policy: ManagedAuthPolicy,
    pub auth_route_config: AuthRouteConfig,
}

impl AuthConfig {
    /// Capture the complete construction inputs without loading credentials.
    pub fn from_config(config: &impl AuthManagerConfig) -> Self {
        Self {
            codex_home: config.codex_home(),
            chatgpt_base_url: Some(config.chatgpt_base_url()),
            openai_base_url: config.openai_base_url(),
            forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id(),
            managed_auth_policy: config.managed_auth_policy(),
            auth_route_config: config.auth_route_config(),
        }
    }

    pub fn is_chatgpt_login_allowed(&self) -> bool {
        self.managed_auth_policy
            .allows_chatgpt_login(self.forced_chatgpt_workspace_id.as_deref())
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        self.managed_auth_policy
            .effective_chatgpt_workspaces(self.forced_chatgpt_workspace_id.as_deref())
    }

    pub fn validate(&self) -> std::io::Result<()> {
        if self.is_chatgpt_login_allowed() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "authentication requirements do not permit ChatGPT login",
            ))
        }
    }

    pub fn allows_auth(&self, auth: &CodexAuth) -> bool {
        let workspaces = self.effective_chatgpt_workspaces();
        validate_auth_restrictions(self.is_chatgpt_login_allowed(), workspaces.as_deref(), auth)
            .is_ok()
    }

    pub async fn load_auth(&self) -> std::io::Result<Option<CodexAuth>> {
        let auth = load_auth(&self.codex_home, self.is_chatgpt_login_allowed()).await?;
        Ok(auth.filter(|auth| self.allows_auth(auth)))
    }
}

fn validate_auth_restrictions(
    allow_chatgpt_login: bool,
    expected_workspaces: Option<&[String]>,
    auth: &CodexAuth,
) -> Result<(), String> {
    if !allow_chatgpt_login {
        return Err("authentication requirements do not permit ChatGPT login".to_string());
    }

    let Some(expected_workspaces) = expected_workspaces else {
        return Ok(());
    };
    let actual_workspace = auth.get_account_id().or_else(|| {
        auth.get_token_data()
            .ok()
            .and_then(|tokens| tokens.id_token.chatgpt_account_id)
    });
    if actual_workspace
        .as_ref()
        .is_some_and(|workspace| expected_workspaces.contains(workspace))
    {
        Ok(())
    } else {
        let actual = actual_workspace.unwrap_or_else(|| "unknown".to_string());
        Err(format!(
            "Login is restricted to workspace(s) {}, but current credentials belong to {actual}",
            expected_workspaces.join(", ")
        ))
    }
}

/// Enforces configured login restrictions against the stored account.
pub async fn enforce_login_restrictions(config: &AuthConfig) -> std::io::Result<()> {
    config.validate()?;
    let Some(workspaces) = config.effective_chatgpt_workspaces() else {
        return Ok(());
    };

    let Some(auth) = load_auth(&config.codex_home, /*allow_chatgpt_login*/ true).await? else {
        return Ok(());
    };

    validate_auth_restrictions(
        /*allow_chatgpt_login*/ true,
        Some(&workspaces),
        &auth,
    )
    .map_err(|message| std::io::Error::new(std::io::ErrorKind::PermissionDenied, message))
}

async fn load_stored_auth(
    codex_home: &Path,
) -> std::io::Result<(Arc<AuthStorage>, Option<AuthDotJson>)> {
    let home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let storage = create_auth_storage(home);
        let auth = storage.load()?;
        Ok((storage, auth))
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn load_auth(
    codex_home: &Path,
    allow_chatgpt_login: bool,
) -> std::io::Result<Option<CodexAuth>> {
    let (storage, stored_auth) = load_stored_auth(codex_home).await?;
    let Some(auth_dot_json) = stored_auth else {
        return Ok(None);
    };
    if !allow_chatgpt_login {
        return Ok(None);
    }
    CodexAuth::from_auth_dot_json(auth_dot_json, storage).map(Some)
}

fn persist_tokens(
    storage: &Arc<AuthStorage>,
    expected: &AuthDotJson,
    response: &RefreshResponse,
) -> std::io::Result<()> {
    storage.update_managed_tokens(expected, &|auth| {
        let Some(tokens) = auth.tokens.as_mut() else {
            return;
        };
        if let Some(refresh_token) = &response.refresh_token {
            tokens.refresh_token.clone_from(refresh_token);
        }
        if let Some(access_token) = &response.access_token {
            tokens.access_token.clone_from(access_token);
            if let Some(id_token) = &response.id_token {
                tokens.id_token.clone_from(id_token);
            }
            auth.last_refresh = Some(Utc::now());
        }
    })
}

#[derive(Clone, PartialEq, Eq)]
struct OAuthRefreshAuthority {
    endpoint: String,
    client_id: String,
}

impl OAuthRefreshAuthority {
    fn from_context(context: Option<&OAuthContext>) -> std::io::Result<Self> {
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

enum OAuthRefreshRequestError {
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
async fn request_chatgpt_token_refresh(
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
    tracing::error!("Failed to refresh token: {status}");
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

struct RefreshResponse {
    id_token: Option<IdTokenInfo>,
    access_token: Option<String>,
    refresh_token: Option<String>,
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

fn usable_refresh_access_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|byte| byte.is_ascii_graphic())
        && access_token_expiration(token)
            .is_ok_and(|expiry| expiry.is_none_or(|expires_at| expires_at > Utc::now()))
}

fn access_token_expiration(
    token: &str,
) -> Result<Option<chrono::DateTime<Utc>>, crate::token_data::IdTokenInfoError> {
    // Opaque legacy tokens have no JWT claims; reject malformed compact tokens.
    if !token.contains('.') {
        return Ok(None);
    }
    parse_jwt_expiration(token)
}

#[derive(Debug, Error)]
#[error("OAuth refresh response did not contain usable replacement credentials")]
struct MalformedRefreshResponse;

fn malformed_refresh_response() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, MalformedRefreshResponse)
}

// Shared constant for token refresh (client id used for oauth token refresh flow)
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

fn refresh_token_endpoint() -> String {
    std::env::var(REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR)
        .unwrap_or_else(|_| REFRESH_TOKEN_URL.to_string())
}

/// Internal cached auth state.
#[derive(Clone)]
struct CachedAuth {
    auth: Option<CodexAuth>,
    // Load state and cached identity share one publication lock.
    load_error: Option<AuthLoadFailure>,
    load_publications: u64,
    last_load_retirement: u64,
    // A failed deletion can leave a revoked login readable in this process.
    retired_managed_lifecycles: Vec<String>,
    policy_epoch: u64,
    /// First policy epoch of the current authenticated identity. Later epochs up to
    /// `policy_epoch` only completed a missing account id within the same login lifecycle.
    identity_epoch: u64,
    /// Permanent refresh failure cached for the current auth snapshot so
    /// later refresh attempts for the same credentials fail fast without network.
    permanent_refresh_failure: Option<AuthScopedRefreshFailure>,
}

#[derive(Clone)]
struct AuthScopedRefreshFailure {
    auth: CodexAuth,
    managed: Option<ManagedRefreshKey>,
    recheck_managed_successor: bool,
    error: RefreshTokenFailedError,
}

impl AuthScopedRefreshFailure {
    fn matches(&self, auth: &CodexAuth) -> bool {
        if let Some(managed) = &self.managed {
            ManagedRefreshKey::from_auth(auth).as_ref() == Some(managed)
        } else {
            AuthManager::auths_equal_for_refresh(Some(auth), Some(&self.auth))
        }
    }
}

#[derive(Clone, PartialEq)]
struct ManagedRefreshKey {
    lifecycle: Option<String>,
    tokens: TokenData,
    authority: OAuthRefreshAuthority,
}

impl ManagedRefreshKey {
    fn from_auth(auth: &CodexAuth) -> Option<Self> {
        let snapshot = auth.current_auth_json();
        Some(Self {
            lifecycle: auth.storage.lifecycle_id(),
            tokens: snapshot.tokens?,
            authority: OAuthRefreshAuthority::from_context(snapshot.oauth_context.as_ref()).ok()?,
        })
    }
}

struct ManagedRefreshOutcome {
    key: ManagedRefreshKey,
    completed_at: Instant,
    error: Option<Arc<std::io::Error>>,
}

impl Debug for CachedAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedAuth")
            .field(
                "auth_mode",
                &self.auth.as_ref().map(CodexAuth::auth_mode),
            )
            .field(
                "permanent_refresh_failure",
                &self
                    .permanent_refresh_failure
                    .as_ref()
                    .map(|failure| failure.error.reason),
            )
            .finish()
    }
}

/// Policy epochs of the current authenticated identity, from its first epoch through the
/// current one. Later epochs in the range only completed a missing account id within the same
/// stored login lifecycle; any other identity or eligibility change starts a new range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyIdentity {
    pub first_epoch: u64,
    pub current_epoch: u64,
}

impl PolicyIdentity {
    /// Whether a decision bound at `epoch` was bound to this same authenticated identity.
    pub fn includes(self, epoch: u64) -> bool {
        (self.first_epoch..=self.current_epoch).contains(&epoch)
    }
}

enum UnauthorizedRecoveryStep {
    Reload,
    RefreshToken,
    Done,
}

enum ReloadOutcome {
    /// Reload was performed and the cached auth changed
    ReloadedChanged,
    /// Reload was performed and the cached auth remained the same
    ReloadedNoChange,
    /// Reload was skipped (missing or mismatched account id)
    Skipped,
}


// UnauthorizedRecovery is a state machine that handles an attempt to refresh the authentication when requests
// to API fail with 401 status code.
// The client calls next() every time it encounters a 401 error, one time per retry.
//
// For ChatGPT based authentication, we:
// 1. Attempt to reload the auth data from disk. We only reload if the account id matches the one the current process is running as.
// 2. Attempt to refresh the token using OAuth token refresh flow.
// If after both steps the server still responds with 401 we let the error bubble to the user.
pub struct UnauthorizedRecovery {
    manager: Arc<AuthManager>,
    step: UnauthorizedRecoveryStep,
    expected_account_id: Option<String>,
    expected_epoch: u64,
    replacement_retried: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnauthorizedRecoveryStepResult {
    auth_state_changed: Option<bool>,
}

impl UnauthorizedRecoveryStepResult {
    pub fn auth_state_changed(&self) -> Option<bool> {
        self.auth_state_changed
    }
}

impl UnauthorizedRecovery {
    fn new(manager: Arc<AuthManager>) -> Self {
        let (expected_epoch, cached_auth) =
            manager.policy_auth_snapshot().unwrap_or((u64::MAX, None));
        let expected_account_id = cached_auth.as_ref().and_then(CodexAuth::get_account_id);
        Self {
            manager,
            step: UnauthorizedRecoveryStep::Reload,
            expected_account_id,
            expected_epoch,
            replacement_retried: false,
        }
    }

    pub fn has_next(&self) -> bool {
        self.manager.auth_cached().is_some() && !matches!(self.step, UnauthorizedRecoveryStep::Done)
    }

    pub fn unavailable_reason(&self) -> &'static str {
        if self.manager.auth_cached().is_none() {
            return "not_chatgpt_auth";
        }

        if matches!(self.step, UnauthorizedRecoveryStep::Done) {
            return "recovery_exhausted";
        }

        "ready"
    }

    pub fn mode_name(&self) -> &'static str {
        "managed"
    }

    pub fn step_name(&self) -> &'static str {
        match self.step {
            UnauthorizedRecoveryStep::Reload => "reload",
            UnauthorizedRecoveryStep::RefreshToken => "refresh_token",
            UnauthorizedRecoveryStep::Done => "done",
        }
    }

    pub async fn next(&mut self) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        let revision = *self.manager.state.auth_change_tx.borrow();
        self.next_with_rejected_revision(Some(revision)).await
    }

    /// Recover credentials from a request that used this immutable auth snapshot.
    pub async fn next_with_auth(
        &mut self,
        rejected_auth: &CodexAuth,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        let revision = self.manager.auth_revision_for_snapshot(rejected_auth);
        self.next_with_rejected_revision(revision).await
    }

    /// The revision must come from the request's actual credential projection,
    /// not from recovery construction or the time its 401 response arrives.
    pub async fn next_with_auth_revision(
        &mut self,
        rejected_revision: u64,
        _rejected_auth: Option<&CodexAuth>,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        self.next_with_rejected_revision(Some(rejected_revision)).await
    }

    async fn next_with_rejected_revision(
        &mut self,
        rejected_revision: Option<u64>,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        if !self.has_next() {
            return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                RefreshTokenFailedReason::Other,
                "No more recovery steps available.",
            )));
        }

        let (current_epoch, current_revision, current_auth) = self.manager.recovery_auth_snapshot()?;
        if current_epoch != self.expected_epoch
            || current_auth.as_ref().and_then(CodexAuth::get_account_id)
                != self.expected_account_id
        {
            self.step = UnauthorizedRecoveryStep::Done;
            return Err(permanent_auth_error(
                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
            ));
        }
        if rejected_revision.is_none_or(|revision| current_revision != revision) {
            return Ok(self.reuse_replacement());
        }
        match self.step {
            UnauthorizedRecoveryStep::Reload => {
                match self
                    .manager
                    .reload_if_account_id_matches(self.expected_account_id.as_deref())
                    .await?
                {
                    ReloadOutcome::ReloadedChanged => {
                        if self.manager.recovery_auth_snapshot()?.0 != self.expected_epoch {
                            self.step = UnauthorizedRecoveryStep::Done;
                            return Err(permanent_auth_error(
                                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
                            ));
                        }
                        self.step = UnauthorizedRecoveryStep::RefreshToken;
                        return Ok(UnauthorizedRecoveryStepResult {
                            auth_state_changed: Some(true),
                        });
                    }
                    ReloadOutcome::ReloadedNoChange => {
                        self.step = UnauthorizedRecoveryStep::RefreshToken;
                        return Ok(UnauthorizedRecoveryStepResult {
                            auth_state_changed: Some(false),
                        });
                    }
                    ReloadOutcome::Skipped => {
                        self.step = UnauthorizedRecoveryStep::Done;
                        return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                            RefreshTokenFailedReason::Other,
                            REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE.to_string(),
                        )));
                    }
                }
            }
            UnauthorizedRecoveryStep::RefreshToken => {
                let refreshed = self.manager
                    .refresh_token_for_recovery(
                        self.expected_epoch,
                        self.expected_account_id.as_deref(),
                        rejected_revision,
                    )
                    .await?;
                if !refreshed {
                    return Ok(self.reuse_replacement());
                }
                self.step = UnauthorizedRecoveryStep::Done;
                return Ok(UnauthorizedRecoveryStepResult {
                    auth_state_changed: Some(true),
                });
            }
            UnauthorizedRecoveryStep::Done => {}
        }
        Ok(UnauthorizedRecoveryStepResult {
            auth_state_changed: None,
        })
    }

    fn reuse_replacement(&mut self) -> UnauthorizedRecoveryStepResult {
        self.step = match self.step {
            UnauthorizedRecoveryStep::Reload => UnauthorizedRecoveryStep::RefreshToken,
            _ if self.replacement_retried => UnauthorizedRecoveryStep::Done,
            UnauthorizedRecoveryStep::RefreshToken => UnauthorizedRecoveryStep::RefreshToken,

            UnauthorizedRecoveryStep::Done => UnauthorizedRecoveryStep::Done,
        };
        // Reusing a predecessor's credentials is not an authority refresh. Keep
        // that step available if the replacement itself is rejected, but allow
        // only one such extra retry so concurrent rotation cannot sustain a loop.
        self.replacement_retried = true;
        UnauthorizedRecoveryStepResult {
            auth_state_changed: Some(true),
        }
    }
}

/// How long an unbroken run of credential read or parse failures may keep the
/// cached identity as its anchor. Covers a file being replaced or a Windows
/// sharing violation; a failure that outlasts it is persistent and publishes
/// as a logout, as every such failure did before anchoring.
const AUTH_LOAD_ANCHOR_GRACE: Duration = Duration::from_secs(10);

/// A recorded credential load failure. Dispatch fails closed while one exists.
#[derive(Clone, Debug)]
struct AuthLoadFailure {
    /// Last load attempt; gates the next retry from `auth()`.
    attempted_at: Instant,
    /// Start of the unbroken run of read or parse failures; bounds how long the
    /// anchor is kept. `None` while only busy transactions have been observed.
    since: Option<Instant>,
    kind: std::io::ErrorKind,
    message: String,
    file_size_error: Option<AuthFileSizeError>,
}

/// Central manager providing a single source of truth for auth.json derived
/// authentication data. It loads once (or on preference change) and then
/// hands out cloned `CodexAuth` values so the rest of the program has a
/// consistent snapshot.
///
/// External modifications to `auth.json` are observed only when a load runs:
/// an explicit `reload()`, the guarded reload before a token refresh, or the
/// once-per-second retry in `auth()` after a recorded load failure. A failed
/// read or parse keeps the cached identity for at most `AUTH_LOAD_ANCHOR_GRACE`
/// while `check_auth_load()` fails closed; a policy denial logs out immediately.
pub struct AuthManager {
    // Gives an admitted refresh commit an owner independent of its caller.
    state: Arc<AuthManagerState>,
}

struct PendingRotation {
    auth: CodexAuth,
    expected: AuthDotJson,
    response: RefreshResponse,
}

#[derive(Debug)]
struct ChatgptLoginRestrictions {
    workspaces: Option<Vec<String>>,
    managed: ManagedAuthPolicy,
}

struct AuthManagerState {
    codex_home: PathBuf,
    inner: RwLock<CachedAuth>,
    auth_change_tx: watch::Sender<u64>,
    login_restrictions: RwLock<ChatgptLoginRestrictions>,
    chatgpt_base_url: Option<String>,
    openai_base_url: Option<String>,
    refresh_lock: Arc<Semaphore>,
    managed_refresh_outcome: Mutex<Option<ManagedRefreshOutcome>>,
    pending_rotation: Mutex<Option<Arc<PendingRotation>>>,
    auth_route_config: AuthRouteConfig,
}

/// Configuration view required to construct a shared [`AuthManager`].
///
/// Implementations should return the auth-related config values for the
/// already-resolved runtime configuration. The primary implementation is
/// `codex_core::config::Config`, but this trait keeps `codex-login` independent
/// from `codex-core`.
pub trait AuthManagerConfig {
    /// Returns the Codex home directory used for auth storage.
    fn codex_home(&self) -> PathBuf;


    /// Returns the workspace IDs that ChatGPT auth should be restricted to, if any.
    fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>>;

    /// Returns administrator-managed authentication restrictions.
    fn managed_auth_policy(&self) -> ManagedAuthPolicy;

    /// Returns the ChatGPT backend base URL used for first-party backend authorization.
    fn chatgpt_base_url(&self) -> String;

    /// Returns the validated loopback endpoint that serves the Codex Responses
    /// contract in place of ChatGPT, if configured.
    fn openai_base_url(&self) -> Option<String>;

    /// Returns route-selection settings for auth-owned clients.
    fn auth_route_config(&self) -> AuthRouteConfig;
}

impl Debug for AuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthManager")
            .field("codex_home", &self.state.codex_home)
            .field("inner", &self.state.inner)
            .field("login_restrictions", &self.state.login_restrictions)
            .field("chatgpt_base_url", &self.state.chatgpt_base_url)
            .field("openai_base_url", &self.state.openai_base_url)
            .field("auth_route_config", &self.state.auth_route_config)
            .finish_non_exhaustive()
    }
}

impl AuthManager {
    /// Create a new manager loading the initial auth from `CODEX_HOME/auth.json`.
    /// Errors are recorded, and `auth()` returns `None` so callers can treat it
    /// as an unauthenticated state.
    pub async fn new(
        codex_home: PathBuf,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        chatgpt_base_url: Option<String>,
        auth_route_config: AuthRouteConfig,
    ) -> Self {
        Self::new_from_auth_config(AuthConfig {
            codex_home,
            chatgpt_base_url,
            openai_base_url: None,
            forced_chatgpt_workspace_id,
            managed_auth_policy: ManagedAuthPolicy::default(),
            auth_route_config,
        })
        .await
    }

    async fn new_from_auth_config(auth_config: AuthConfig) -> Self {
        let (managed_auth, load_error) = match auth_config.load_auth().await {
            Ok(auth) => (auth, None),
            Err(err) => {
                let now = Instant::now();
                (None, Some(AuthLoadFailure {
                    attempted_at: now,
                    since: (err.kind() != std::io::ErrorKind::WouldBlock).then_some(now),
                    kind: err.kind(),
                    message: err.to_string(),
                    file_size_error: AuthFileSizeError::from_io(&err),
                }))
            }
        };
        let AuthConfig {
            codex_home,
            chatgpt_base_url,
            openai_base_url,
            forced_chatgpt_workspace_id,
            managed_auth_policy,
            auth_route_config,
        } = auth_config;
        let (auth_change_tx, _auth_change_rx) = watch::channel(0);
        Self {
            state: Arc::new(AuthManagerState {
                codex_home,
                inner: RwLock::new(CachedAuth {
                    auth: managed_auth,
                    load_error,
                    load_publications: 0,
                    last_load_retirement: 0,
                    retired_managed_lifecycles: Vec::new(),
                    policy_epoch: 0,
                    identity_epoch: 0,
                    permanent_refresh_failure: None,
                }),
                auth_change_tx,
                login_restrictions: RwLock::new(ChatgptLoginRestrictions {
                    workspaces: forced_chatgpt_workspace_id,
                    managed: managed_auth_policy,
                }),
                chatgpt_base_url,
                openai_base_url,
                refresh_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
                managed_refresh_outcome: Mutex::new(None),
                pending_rotation: Mutex::new(None),
                auth_route_config,
            }),
        }
    }

    /// The validated loopback endpoint serving the Codex Responses contract in
    /// place of ChatGPT, if configured. Model requests use this base.
    pub fn openai_base_url(&self) -> Option<&str> {
        self.state.openai_base_url.as_deref()
    }

    /// Current cached auth (clone) without attempting a refresh.
    pub fn auth_cached(&self) -> Option<CodexAuth> {
        self.state.inner
            .read()
            .ok()
            .and_then(|cached| cached.auth.clone())
    }

    /// Identity/eligibility generation, independent of same-identity token rotation.
    pub fn policy_auth_snapshot(&self) -> std::io::Result<(u64, Option<CodexAuth>)> {
        let cached = self.state
            .inner
            .read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Ok((cached.policy_epoch, cached.auth.clone()))
    }

    /// Request credential revision, or None when this snapshot is already stale.
    /// Read the revision while holding the cache lock that publishes it.
    pub fn auth_revision_for_snapshot(&self, auth: &CodexAuth) -> Option<u64> {
        let cached = self.state.inner.read().ok()?;
        Self::auths_equal_for_refresh(Some(auth), cached.auth.as_ref())
            .then(|| *self.state.auth_change_tx.borrow())
    }

    fn recovery_auth_snapshot(&self) -> std::io::Result<(u64, u64, Option<CodexAuth>)> {
        let cached = self.state.inner.read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Ok((cached.policy_epoch, *self.state.auth_change_tx.borrow(), cached.auth.clone()))
    }

    /// Linearize a synchronous policy publication against identity transitions.
    /// The callback must not re-enter this manager or perform blocking work.
    pub fn with_policy_auth_epoch<T>(
        &self,
        epoch: u64,
        publish: impl FnOnce() -> T,
    ) -> std::io::Result<T> {
        let cached = self.state
            .inner
            .read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        if cached.policy_epoch != epoch {
            return Err(std::io::Error::other(
                "authentication changed while loading managed policy",
            ));
        }
        Ok(publish())
    }

    /// Linearize credential use, rather than identity-only work, against load
    /// failure and policy publication. The callback must be synchronous and
    /// must not re-enter this manager or perform blocking work.
    pub fn with_usable_auth<T>(
        &self,
        epoch: u64,
        use_auth: impl FnOnce(&CodexAuth, u64, bool) -> T,
    ) -> std::io::Result<T> {
        let cached = self.state.inner.read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        if cached.policy_epoch != epoch {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "authentication changed before credential use",
            ));
        }
        Self::check_cached_auth_load(&cached)?;
        let auth = cached.auth.as_ref().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "no credentials are available")
        })?;
        let revision = *self.state.auth_change_tx.borrow();
        let refresh_failed = cached.permanent_refresh_failure.as_ref()
            .is_some_and(|failure| failure.matches(auth));
        Ok(use_auth(auth, revision, refresh_failed))
    }

    /// Linearize a synchronous policy rebind against identity transitions.
    /// The callback must not re-enter this manager or perform blocking work.
    pub fn with_policy_identity<T>(
        &self,
        publish: impl FnOnce(PolicyIdentity) -> T,
    ) -> std::io::Result<T> {
        let cached = self.state
            .inner
            .read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Ok(publish(PolicyIdentity {
            first_epoch: cached.identity_epoch,
            current_epoch: cached.policy_epoch,
        }))
    }

    /// Subscribes to cached auth changes that can affect request recovery.
    pub fn auth_change_receiver(&self) -> watch::Receiver<u64> {
        self.state.auth_change_tx.subscribe()
    }

    pub fn refresh_failure_for_auth(&self, auth: &CodexAuth) -> Option<RefreshTokenFailedError> {
        self.state.inner.read().ok().and_then(|cached| {
            cached
                .permanent_refresh_failure
                .as_ref()
                .filter(|failure| failure.matches(auth))
                .map(|failure| failure.error.clone())
        })
    }

    /// Current cached auth (clone). `None` when not logged in, after a policy
    /// denial, or after a load failure that outlasted `AUTH_LOAD_ANCHOR_GRACE`.
    /// While a younger load failure is recorded, returns the anchored identity
    /// and retries the load at most once per second; callers that dispatch
    /// credentials must also consult `check_auth_load()`. For managed ChatGPT
    /// auth that needs a proactive refresh and has no recorded load failure,
    /// first performs a guarded reload and then refreshes only if the on-disk
    /// auth is unchanged.
    #[instrument(level = "trace", skip_all)]
    pub async fn auth(&self) -> Option<CodexAuth> {
        let (expected_epoch, initial_auth) = self.policy_auth_snapshot().ok()?;
        let retry_load = self.state
            .inner
            .read()
            .ok()
            .and_then(|cached| {
                cached.load_error
                    .as_ref()
                    .map(|failure| failure.attempted_at.elapsed() >= Duration::from_secs(1))
            })
            .unwrap_or(false);
        if retry_load {
            let admitted = self.state.inner.write().ok().is_some_and(|mut cached| {
                if let Some(failure) = cached.load_error.as_mut()
                    && failure.attempted_at.elapsed() >= Duration::from_secs(1)
                {
                    failure.attempted_at = Instant::now();
                    true
                } else {
                    false
                }
            });
            if admitted {
                self.retry_failed_auth_load().await;
            }
        }
        let auth = self.auth_cached()?;
        // Unreadable stored credentials cannot be refreshed; the guarded reload
        // inside the refresh would fail and log on every call until a load succeeds.
        if self.check_auth_load().is_ok()
            && Self::should_refresh_proactively(&auth)
            && let Err(err) = self.refresh_token_internal(/*proactive*/ true).await
        {
            tracing::error!("Failed to refresh token: {}", err);
            let (epoch, current) = self.policy_auth_snapshot().ok()?;
            return if epoch == expected_epoch {
                current
            } else {
                None
            };
        }
        let (epoch, current) = self.policy_auth_snapshot().ok()?;
        if initial_auth.is_some() && epoch != expected_epoch {
            None
        } else {
            current
        }
    }

    /// Reloads auth from the active source. Returns whether the auth value changed.
    /// A transient load failure keeps the cached identity (see `record_load_failure`).
    pub async fn reload(&self) -> bool {
        tracing::info!("Reloading auth");
        self.reload_with(/*keep_anchor*/ true).await.is_ok_and(|(changed, _)| changed)
    }

    /// Reload after an explicit login publishes new credentials or a logout
    /// retires stored credentials. A failed load, including a busy store, must
    /// not keep the previous identity as an anchor.
    pub async fn reload_after_identity_transition(&self) -> std::io::Result<Option<AuthMode>> {
        tracing::info!("Reloading auth after explicit identity transition");
        self.reload_with(/*keep_anchor*/ false).await.map(|(_, mode)| mode)
    }

    async fn reload_with(&self, keep_anchor: bool) -> std::io::Result<(bool, Option<AuthMode>)> {
        let started = self.start_load_publication(keep_anchor)?;
        match self.load_auth().await {
            Ok(auth) => {
                let mode = auth.as_ref().map(CodexAuth::auth_mode);
                match self.publish_loaded_auth(auth, started) {
                    Ok((changed, _)) => Ok((changed, mode)),
                    Err(err) => {
                        if !keep_anchor {
                            self.record_load_failure(&err, started, keep_anchor);
                        }
                        Err(err)
                    }
                }
            }
            Err(err) => {
                let changed = self.record_load_failure(&err, started, keep_anchor);
                if keep_anchor {
                    Ok((changed, None))
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Retries a failed credential load from `auth()`. Same publication rules
    /// as `reload()`; logged separately so the retry path is attributable.
    async fn retry_failed_auth_load(&self) {
        tracing::info!("Retrying failed auth load");
        let Ok(started) = self.load_publication_revision() else {
            return;
        };
        match self.load_auth().await {
            Ok(auth) => {
                if let Ok((changed, _)) = self.publish_loaded_auth(auth, started) {
                    tracing::info!("Reloaded auth after failed load, changed: {changed}");
                }
            }
            Err(err) => {
                self.record_load_failure(&err, started, /*keep_anchor*/ true);
            }
        }
    }

    /// Distinguishes missing credentials from an unavailable or malformed store.
    pub fn check_auth_load(&self) -> std::io::Result<()> {
        let cached = self.state.inner.read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::check_cached_auth_load(&cached)
    }

    fn check_cached_auth_load(cached: &CachedAuth) -> std::io::Result<()> {
        if let Some(failure) = cached.load_error.as_ref() {
            if let Some(error) = failure.file_size_error {
                return Err(error.into_io());
            }
            return Err(std::io::Error::new(
                failure.kind,
                format!("credentials unavailable: {}", failure.message),
            ));
        }
        Ok(())
    }

    fn load_publication_revision(&self) -> std::io::Result<u64> {
        self.state.inner
            .read()
            .map(|cached| cached.load_publications)
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))
    }

    fn start_load_publication(&self, keep_anchor: bool) -> std::io::Result<u64> {
        if keep_anchor {
            return self.load_publication_revision();
        }
        // The explicit transition already replaced or retired the store's old
        // identity. Fence reloads that read that predecessor before this point.
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::advance_load_retirement(&mut cached);
        cached.load_error = Some(AuthLoadFailure {
            attempted_at: Instant::now(),
            since: None,
            kind: std::io::ErrorKind::WouldBlock,
            message: "authentication transition is publishing credentials".into(),
            file_size_error: None,
        });
        Ok(cached.load_publications)
    }

    fn advance_load_retirement(cached: &mut CachedAuth) {
        cached.load_publications += 1;
        cached.last_load_retirement = cached.load_publications;
    }

    /// Publishes success and clears its load error in the same critical
    /// section. A superseded load must not undo an explicit identity transition
    /// or a logout published by the load recorder. The second result tracks
    /// refresh changes.
    fn publish_loaded_auth(
        &self,
        auth: Option<CodexAuth>,
        started: u64,
    ) -> std::io::Result<(bool, bool)> {
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::check_load_publication(&cached, started)?;
        if cached.load_publications != started {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "newer authentication was published while credentials were loading",
            ));
        }
        if auth.as_ref().and_then(CodexAuth::lifecycle_id).is_some_and(|lifecycle| {
            cached.retired_managed_lifecycles.contains(&lifecycle)
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "retired credentials remain in storage",
            ));
        }
        let result = self.publish_auth_locked(&mut cached, auth);
        drop(cached);
        Self::trace_auth_publication(result.0);
        Ok(result)
    }

    fn check_load_publication(cached: &CachedAuth, started: u64) -> std::io::Result<()> {
        if started < cached.last_load_retirement {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "authentication was retired while credentials were loading",
            ));
        }
        Ok(())
    }

    fn publish_auth_locked(&self, cached: &mut CachedAuth, auth: Option<CodexAuth>) -> (bool, bool) {
        cached.load_error = None;
        cached.load_publications += 1;
        if auth.is_none() {
            cached.last_load_retirement = cached.load_publications;
        }
        self.set_cached_auth_locked(cached, auth)
    }

    /// Records a failed credential load and keeps dispatch fail-closed. A read
    /// or parse failure is not a logout: the cached identity stays as the
    /// anchor, so a store that is briefly unreadable while being replaced does
    /// not move the policy epoch. A policy denial, a run of read or parse
    /// failures older than `AUTH_LOAD_ANCHOR_GRACE`, or `keep_anchor == false`
    /// publishes a logout. Store contention leaves the identity anchored and
    /// does not count towards that run. A policy denial takes precedence over an overlapping success,
    /// but even a denial cannot cross an identity retirement fence.
    /// Returns whether cached auth changed.
    fn record_load_failure(&self, err: &std::io::Error, started: u64, keep_anchor: bool) -> bool {
        let policy_denied = is_auth_policy_denial(err);
        let busy = err.kind() == std::io::ErrorKind::WouldBlock;
        let Ok(mut cached) = self.state.inner.write() else {
            return false;
        };
        if started < cached.last_load_retirement
            || (!policy_denied && cached.load_publications != started)
        {
            return false;
        }
        let now = Instant::now();
        let run_start = cached.load_error.as_ref().and_then(|failure| failure.since);
        let since = if busy {
            run_start
        } else {
            Some(run_start.unwrap_or(now))
        };
        cached.load_error = Some(AuthLoadFailure {
            attempted_at: now,
            since,
            kind: err.kind(),
            message: err.to_string(),
            file_size_error: AuthFileSizeError::from_io(err),
        });
        if keep_anchor
            && !policy_denied
            && (busy
                || since.is_none_or(|since| now.duration_since(since) < AUTH_LOAD_ANCHOR_GRACE))
        {
            return false;
        }
        Self::advance_load_retirement(&mut cached);
        let (changed, _) = self.set_cached_auth_locked(&mut cached, None);
        drop(cached);
        Self::trace_auth_publication(changed);
        if changed && policy_denied {
            tracing::info!("Stored credentials are denied by login policy; logged out");
        } else if changed && keep_anchor {
            tracing::info!("Credential load failure persisted past the anchor grace; logged out");
        }
        changed
    }

    async fn reload_if_account_id_matches(
        &self,
        expected_account_id: Option<&str>,
    ) -> std::io::Result<ReloadOutcome> {
        let expected_account_id = match expected_account_id {
            Some(account_id) => account_id,
            None => {
                tracing::info!("Skipping auth reload because no account id is available.");
                return Ok(ReloadOutcome::Skipped);
            }
        };

        let started = self.load_publication_revision()?;
        let new_auth = match self.load_auth().await {
            Ok(auth) => auth,
            Err(err) => {
                // Preserve the recovery identity and its revision for a
                // transient failure, but keep dispatch fail-closed until a
                // successful credential load. A policy denial or a
                // persistent failure publishes a logout.
                self.record_load_failure(&err, started, /*keep_anchor*/ true);
                return Err(err);
            }
        };
        let new_account_id = new_auth.as_ref().and_then(CodexAuth::get_account_id);

        if new_account_id.as_deref() != Some(expected_account_id) {
            let found_account_id = new_account_id.as_deref().unwrap_or("unknown");
            tracing::info!(
                "Skipping auth reload due to account id mismatch (expected: {expected_account_id}, found: {found_account_id})"
            );
            return Ok(ReloadOutcome::Skipped);
        }

        tracing::info!("Reloading auth for account {expected_account_id}");
        let (_, refresh_changed) = self.publish_loaded_auth(new_auth, started)?;
        Ok(if refresh_changed {
            ReloadOutcome::ReloadedChanged
        } else {
            ReloadOutcome::ReloadedNoChange
        })
    }

    fn auths_equal_for_refresh(a: Option<&CodexAuth>, b: Option<&CodexAuth>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let a_auth = a.state.snapshot();
                let b_auth = b.state.snapshot();
                match (a_auth.tokens.as_ref(), b_auth.tokens.as_ref()) {
                    (Some(a_tokens), Some(b_tokens)) => {
                        a.lifecycle_id() == b.lifecycle_id()
                            && a_tokens.access_token == b_tokens.access_token
                            && a_tokens.account_id == b_tokens.account_id
                            && a_tokens.id_token.chatgpt_account_is_fedramp
                                == b_tokens.id_token.chatgpt_account_is_fedramp
                    }
                    (None, None) => a.lifecycle_id() == b.lifecycle_id(),
                    _ => false,
                }
            }
            _ => false,
        }
    }
    /// Records a permanent refresh failure only if the failed refresh was
    /// attempted against the auth snapshot that is still cached.
    fn record_permanent_refresh_failure_if_unchanged(
        &self,
        attempted_auth: &CodexAuth,
        managed: Option<ManagedRefreshKey>,
        recheck_managed_successor: bool,
        error: &RefreshTokenFailedError,
    ) {
        let failure = AuthScopedRefreshFailure {
            auth: attempted_auth.clone(),
            managed,
            recheck_managed_successor,
            error: error.clone(),
        };
        if let Ok(mut guard) = self.state.inner.write()
            && guard.auth.as_ref().is_some_and(|auth| failure.matches(auth))
        {
            guard.permanent_refresh_failure = Some(failure);
        }
    }

    async fn load_auth(&self) -> std::io::Result<Option<CodexAuth>> {
        let (allow_chatgpt_login, effective_chatgpt_workspaces) =
            self.chatgpt_login_restrictions();
        load_auth(&self.state.codex_home, allow_chatgpt_login)
            .await
            .map(|auth| {
                auth.filter(|auth| {
                    validate_auth_restrictions(
                        allow_chatgpt_login,
                        effective_chatgpt_workspaces.as_deref(),
                        auth,
                    )
                    .is_ok()
                })
            })
    }
    fn set_cached_auth(&self, new_auth: Option<CodexAuth>) -> bool {
        let result = self.state.inner
            .write()
            .ok()
            .map(|mut cached| self.publish_auth_locked(&mut cached, new_auth).0);
        if let Some(changed) = result {
            Self::trace_auth_publication(changed);
        }
        result.unwrap_or(false)
    }

    fn trace_auth_publication(changed: bool) {
        tracing::info!("Reloaded auth, changed: {changed}");
    }

    fn set_cached_auth_locked(
        &self,
        guard: &mut CachedAuth,
        new_auth: Option<CodexAuth>,
    ) -> (bool, bool) {
        let previous = guard.auth.as_ref();
        let auth_changed_for_refresh =
            !Self::auths_equal_for_refresh(previous, new_auth.as_ref());
        let changed = auth_changed_for_refresh
            || match (previous, new_auth.as_ref()) {
                (Some(a), Some(b)) => a.state.snapshot() != b.state.snapshot(),
                _ => false,
            };
        let policy_scope = |auth: &CodexAuth| {
            (
                auth.auth_mode(),
                auth.get_chatgpt_user_id(),
                auth.get_account_id(),
                auth.account_plan_type(),
                auth.lifecycle_id(),
            )
        };
        let previous_scope = previous.map(policy_scope);
        let next_scope = new_auth.as_ref().map(policy_scope);
        let policy_changed = previous_scope != next_scope;
        // A missing account id that becomes known within the same stored login lifecycle
        // completes the current identity. Any other scope change starts a new identity.
        let completes_identity = match (previous_scope, next_scope) {
            (
                Some((mode, user_id, None, plan, Some(lifecycle))),
                Some((
                    next_mode,
                    next_user_id,
                    Some(_),
                    next_plan,
                    Some(next_lifecycle),
                )),
            ) => {
                mode == next_mode
                    && user_id == next_user_id
                    && plan == next_plan
                    && lifecycle == next_lifecycle
            }
            _ => false,
        };
        if policy_changed {
            guard.policy_epoch += 1;
            if !completes_identity {
                guard.identity_epoch = guard.policy_epoch;
                guard.last_load_retirement = guard.load_publications;
                self.clear_managed_refresh_outcome();
            }
        }
        if guard.permanent_refresh_failure.as_ref().is_some_and(|failure| {
            !new_auth.as_ref().is_some_and(|auth| failure.matches(auth))
        }) {
            guard.permanent_refresh_failure = None;
        }
        guard.auth = new_auth;
        if auth_changed_for_refresh || policy_changed {
            self.state.auth_change_tx.send_modify(|revision| *revision += 1);
        }
        (changed, auth_changed_for_refresh)
    }

    pub fn set_forced_chatgpt_workspace_id(&self, workspace_id: Option<Vec<String>>) {
        if let Err(error) = self.update_login_restrictions(workspace_id, /*managed*/ None) {
            tracing::error!(%error, "failed to update forced login workspace");
        }
    }

    /// Credential-store ownership is process-scoped; do not report a successful
    /// write to a new `CODEX_HOME` while this manager still reads and retires the old one.
    pub fn check_credential_store_config(
        &self,
        config: &impl AuthManagerConfig,
    ) -> std::io::Result<()> {
        if self.state.codex_home != config.codex_home() {
            return Err(std::io::Error::other(
                "credential-store configuration changed; restart the app server before account operations",
            ));
        }
        Ok(())
    }

    /// Rebind the workspace and managed policy from one resolved configuration.
    /// Restrictions -> cache is the publication order; no IO or await
    /// occurs under these locks. Retire in-flight loads before clearing the cache.
    pub fn set_login_restrictions(
        &self,
        workspaces: Option<Vec<String>>,
        managed: ManagedAuthPolicy,
    ) -> std::io::Result<bool> {
        self.update_login_restrictions(workspaces, Some(managed))
    }

    fn update_login_restrictions(
        &self,
        workspaces: Option<Vec<String>>,
        managed: Option<ManagedAuthPolicy>,
    ) -> std::io::Result<bool> {
        let mut restrictions = self.state.login_restrictions.write()
            .map_err(|_| std::io::Error::other("login restrictions lock is poisoned"))?;
        if restrictions.workspaces == workspaces
            && managed.as_ref().is_none_or(|managed| managed == &restrictions.managed)
        {
            return Ok(false);
        }
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        restrictions.workspaces = workspaces;
        if let Some(managed) = managed {
            restrictions.managed = managed;
        }
        Self::advance_load_retirement(&mut cached);
        cached.load_error = None;
        cached.auth = None;
        cached.permanent_refresh_failure = None;
        self.clear_managed_refresh_outcome();
        cached.policy_epoch += 1;
        cached.identity_epoch = cached.policy_epoch;
        self.state.auth_change_tx.send_modify(|revision| *revision += 1);
        Ok(true)
    }

    pub fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>> {
        self.state.login_restrictions
            .read()
            .ok()
            .and_then(|guard| guard.workspaces.clone())
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restrictions.managed.effective_chatgpt_workspaces(restrictions.workspaces.as_deref())
    }

    pub fn is_chatgpt_login_allowed(&self) -> bool {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restrictions.managed.allows_chatgpt_login(restrictions.workspaces.as_deref())
    }

    fn chatgpt_login_restrictions(&self) -> (bool, Option<Vec<String>>) {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let forced = restrictions.workspaces.as_deref();
        (
            restrictions.managed.allows_chatgpt_login(forced),
            restrictions.managed.effective_chatgpt_workspaces(forced),
        )
    }

    /// Convenience constructor returning an `Arc` wrapper.
    pub async fn shared(
        codex_home: PathBuf,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        chatgpt_base_url: Option<String>,
        auth_route_config: AuthRouteConfig,
    ) -> Arc<Self> {
        Arc::new(
            Self::new(
                codex_home,
                forced_chatgpt_workspace_id,
                chatgpt_base_url,
                auth_route_config,
            )
            .await,
        )
    }

    /// Convenience constructor returning an `Arc` wrapper from resolved config.
    pub async fn shared_from_config(config: &impl AuthManagerConfig) -> Arc<Self> {
        Self::shared_from_auth_config(AuthConfig::from_config(config)).await
    }

    /// Builds a shared manager using restrictions resolved before authentication.
    pub async fn shared_from_auth_config(auth_config: AuthConfig) -> Arc<Self> {
        Arc::new(Self::new_from_auth_config(auth_config).await)
    }

    pub fn unauthorized_recovery(self: &Arc<Self>) -> UnauthorizedRecovery {
        UnauthorizedRecovery::new(Arc::clone(self))
    }

    /// Attempt to refresh the token by first performing a guarded reload from
    /// the active auth source. If the loaded token differs from the cached token,
    /// we can assume that the source already refreshed it. Otherwise, ask the
    /// token authority to refresh.
    pub async fn refresh_token(&self) -> Result<(), RefreshTokenError> {
        self.refresh_token_internal(/*proactive*/ false).await
    }

    async fn refresh_token_internal(&self, proactive: bool) -> Result<(), RefreshTokenError> {
        let started = Instant::now();
        let auth_revision = *self.state.auth_change_tx.borrow();
        let refresh_permit = Arc::new(
            Arc::clone(&self.state.refresh_lock)
                .acquire_owned()
                .await
                .map_err(|_| {
                    RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                        RefreshTokenFailedReason::Other,
                        REFRESH_TOKEN_UNKNOWN_MESSAGE.to_string(),
                    ))
                })?,
        );
        if self.commit_pending_rotation(&refresh_permit).await?
            || *self.state.auth_change_tx.borrow() != auth_revision
        {
            return Ok(());
        }
        let auth_before_reload = self.auth_cached();
        if let Some(key) = auth_before_reload.as_ref().and_then(ManagedRefreshKey::from_auth)
            && self.reuse_managed_refresh_outcome(&key, started)?
        {
            return Ok(());
        }
        // A queued proactive caller may have observed an expired token before
        // another caller refreshed it. Recheck under the same refresh lock to
        // avoid repeating storage reads, client construction, and token rotation.
        // Explicit refresh and unauthorized recovery keep their existing behavior.
        if proactive
            && !auth_before_reload
                .as_ref()
                .is_some_and(Self::should_refresh_proactively)
        {
            return Ok(());
        }
        let expected_account_id = auth_before_reload
            .as_ref()
            .and_then(CodexAuth::get_account_id);

        match self
            .reload_if_account_id_matches(expected_account_id.as_deref())
            .await?
        {
            ReloadOutcome::ReloadedChanged => {
                tracing::info!("Skipping token refresh because auth changed after guarded reload.");
                Ok(())
            }
            ReloadOutcome::ReloadedNoChange => {
                self.refresh_token_from_authority_impl(&refresh_permit, started).await
            }
            ReloadOutcome::Skipped => Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                RefreshTokenFailedReason::Other,
                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE.to_string(),
            ))),
        }
    }

    /// Attempt to refresh the current auth token from the authority that issued
    /// it and update the shared cache. If the token refresh fails, returns the
    /// error to the caller.
    pub async fn refresh_token_from_authority(&self) -> Result<(), RefreshTokenError> {
        // Several sessions can reject the same credentials at once. Serialize
        // refreshes, but do not rotate credentials that a preceding waiter has
        // already replaced. A later refresh can run outside the failure cooldown.
        let started = Instant::now();
        let auth_revision = *self.state.auth_change_tx.borrow();
        let refresh_permit = Arc::new(
            Arc::clone(&self.state.refresh_lock)
                .acquire_owned()
                .await
                .map_err(|_| {
                    RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                        RefreshTokenFailedReason::Other,
                        REFRESH_TOKEN_UNKNOWN_MESSAGE.to_string(),
                    ))
                })?,
        );
        if *self.state.auth_change_tx.borrow() != auth_revision {
            return Ok(());
        }
        self.refresh_token_from_authority_impl(&refresh_permit, started).await
    }

    async fn refresh_token_from_authority_impl(
        &self,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
        started: Instant,
    ) -> Result<(), RefreshTokenError> {
        self.refresh_token_from_snapshot(self.auth_cached(), refresh_permit, started)
            .await
    }

    async fn refresh_token_for_recovery(
        &self,
        epoch: u64,
        account: Option<&str>,
        rejected_revision: Option<u64>,
    ) -> Result<bool, RefreshTokenError> {
        let started = Instant::now();
        let refresh_permit = Arc::new(
            Arc::clone(&self.state.refresh_lock)
                .acquire_owned()
                .await
                .map_err(|_| std::io::Error::other("auth refresh lock closed"))?,
        );
        let (current_epoch, current_revision, auth) = self.recovery_auth_snapshot()?;
        if current_epoch != epoch
            || auth.as_ref().and_then(CodexAuth::get_account_id).as_deref() != account
        {
            return Err(permanent_auth_error(
                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
            ));
        }
        if rejected_revision.is_none_or(|revision| current_revision != revision) {
            // A preceding recovery replaced the rejected credentials while we
            // waited. Retry those credentials instead of rotating them again.
            // Identity/eligibility checks above must still run on this path.
            return Ok(false);
        }
        let managed = auth.is_some();
        self.refresh_token_from_snapshot(auth, &refresh_permit, started)
            .await?;
        if managed {
            let (next_epoch, next_revision, _) = self.recovery_auth_snapshot()?;
            if next_epoch != epoch {
                return Err(permanent_auth_error(REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE));
            }
            if next_revision == current_revision {
                return Err(std::io::Error::other(
                    "OAuth refresh did not replace the rejected request credentials",
                ).into());
            }
        }
        Ok(true)
    }

    async fn refresh_token_from_snapshot(
        &self,
        snapshot: Option<CodexAuth>,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
        started: Instant,
    ) -> Result<(), RefreshTokenError> {
        if self.commit_pending_rotation(refresh_permit).await? {
            return Ok(());
        }
        tracing::info!("Refreshing token");

        let auth = match snapshot {
            Some(auth) => auth,
            None => return Ok(()),
        };
        let permanent = self.state.inner.read().ok().and_then(|cached| {
            cached.permanent_refresh_failure.as_ref()
                .filter(|failure| failure.matches(&auth))
                .map(|failure| (failure.error.clone(), failure.recheck_managed_successor))
        });
        if let Some((error, recheck_managed_successor)) = permanent {
            if recheck_managed_successor {
                let expected = auth.current_auth_json();
                if self.adopt_managed_refresh_replacement(&auth, &expected).await? {
                    return Ok(());
                }
            }
            return Err(RefreshTokenError::Permanent(error));
        }

        self.refresh_and_persist_chatgpt_token(&auth, refresh_permit, started)
            .await
    }

    fn reuse_managed_refresh_outcome(
        &self,
        key: &ManagedRefreshKey,
        started: Instant,
    ) -> std::io::Result<bool> {
        let outcome = self.state.managed_refresh_outcome.lock()
            .map_err(|_| std::io::Error::other("managed refresh result lock poisoned"))?;
        if let Some(outcome) = outcome.as_ref()
            && &outcome.key == key
        {
            let overlapped = started <= outcome.completed_at;
            if let Some(error) = outcome.error.as_ref()
                && (overlapped || outcome.completed_at.elapsed() < MANAGED_REFRESH_RETRY_DELAY)
            {
                return Err(std::io::Error::new(error.kind(), Arc::clone(error)));
            }
            return Ok(overlapped);
        }
        Ok(false)
    }

    fn record_managed_refresh_outcome(
        &self,
        key: ManagedRefreshKey,
        error: Option<&std::io::Error>,
    ) {
        let Ok(cached) = self.state.inner.read() else {
            return;
        };
        if cached.auth.as_ref().and_then(ManagedRefreshKey::from_auth).as_ref() != Some(&key) {
            return;
        }
        if let Ok(mut outcome) = self.state.managed_refresh_outcome.lock() {
            *outcome = Some(ManagedRefreshOutcome {
                key,
                completed_at: Instant::now(),
                error: error.map(|error| {
                    Arc::new(std::io::Error::new(error.kind(), error.to_string()))
                }),
            });
        }
    }

    // Called in cache -> refresh-result order; readers never acquire both in
    // the opposite order. Do not keep old credential material after retirement.
    fn clear_managed_refresh_outcome(&self) {
        if let Ok(mut outcome) = self.state.managed_refresh_outcome.lock() {
            *outcome = None;
        }
    }

    /// Log out by deleting the on‑disk auth.json (if present). Returns Ok(true)
    /// if a file was removed, Ok(false) if no auth file existed. On success,
    /// reloads the in‑memory auth cache so callers immediately observe the
    /// unauthenticated state.
    pub async fn logout(&self) -> std::io::Result<bool> {
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                // Do not hold auth or process-local storage locks during filesystem operations.
                // A store failure leaves the active provider and cache unchanged.
                let removed = logout(&manager.state.codex_home)?;
                manager.set_cached_auth(None);
                Ok::<_, std::io::Error>(removed)
            })
            .await
            .map_err(std::io::Error::other)??;
            manager.reload().await;
            Ok(removed)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub async fn logout_with_revoke(&self) -> std::io::Result<bool> {
        let snapshot = PreparedAuthLogout::capture_async(&self.state.codex_home).await?;
        let retiring_lifecycle = snapshot.lifecycle();
        if let Err(err) = revoke_auth_tokens(snapshot.auth(), &self.state.auth_route_config).await {
            tracing::warn!("failed to revoke auth tokens during logout: {err}");
        }
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                match snapshot.retire() {
                    Ok((removed, _)) => Ok(removed),
                    Err(err) => {
                        if snapshot.auth().is_some() {
                            // The store may have advanced its revision before reporting a failed
                            // delete. Neither incarnation of the retiring login may publish again.
                            manager.fence_failed_retirement([retiring_lifecycle, snapshot.lifecycle()]);
                        }
                        Err(err)
                    }
                }
            })
            .await
            .map_err(std::io::Error::other)??;
            let _ = manager.reload_after_identity_transition().await;
            Ok(removed)
        })
        .await
        .map_err(std::io::Error::other)?
    }
    fn fence_failed_retirement(&self, lifecycles: [Option<String>; 2]) {
        let Ok(mut cached) = self.state.inner.write() else {
            return;
        };
        let current = cached.auth.as_ref().and_then(CodexAuth::lifecycle_id);
        let mut retires_current = false;
        for lifecycle in lifecycles.into_iter().flatten() {
            retires_current |= current.as_ref() == Some(&lifecycle);
            if !cached.retired_managed_lifecycles.contains(&lifecycle) {
                cached.retired_managed_lifecycles.push(lifecycle);
            }
        }
        if retires_current {
            Self::advance_load_retirement(&mut cached);
            cached.load_error = Some(AuthLoadFailure {
                attempted_at: Instant::now(),
                since: None,
                kind: std::io::ErrorKind::PermissionDenied,
                message: "credential retirement did not finish; log in again".into(),
                file_size_error: None,
            });
            let (changed, _) = self.set_cached_auth_locked(&mut cached, None);
            drop(cached);
            Self::trace_auth_publication(changed);
        }
    }

    /// Returns the auth mode of the current authentication.
    pub fn auth_mode(&self) -> Option<AuthMode> {
        self.auth_cached().as_ref().map(CodexAuth::auth_mode)
    }
    pub fn has_auth(&self) -> bool {
        self.auth_cached().is_some()
    }

    fn should_refresh_proactively(auth: &CodexAuth) -> bool {
        let auth_dot_json = auth.state.snapshot();
        if let Some(tokens) = auth_dot_json.tokens.as_ref() {
            match auth.state.access_expiration.get_or_init(|| {
                access_token_expiration(&tokens.access_token)
            }) {
                Ok(Some(expires_at)) => {
                    return *expires_at
                        <= Utc::now()
                            + chrono::Duration::minutes(CHATGPT_ACCESS_TOKEN_REFRESH_WINDOW_MINUTES);
                }
                Err(_) => return true,
                Ok(None) => {}
            }
        }
        let last_refresh = match auth_dot_json.last_refresh {
            Some(last_refresh) => last_refresh,
            None => return false,
        };
        last_refresh < Utc::now() - chrono::Duration::days(TOKEN_REFRESH_INTERVAL)
    }

    async fn refresh_and_persist_chatgpt_token(
        &self,
        auth: &CodexAuth,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
        started: Instant,
    ) -> Result<(), RefreshTokenError> {
        let expected = auth.current_auth_json();
        let tokens = expected.tokens.clone()
            .ok_or_else(|| std::io::Error::other("Token data is not available."))?;
        let authority = OAuthRefreshAuthority::from_context(expected.oauth_context.as_ref())?;
        let key = ManagedRefreshKey {
            lifecycle: auth.storage.lifecycle_id(),
            tokens,
            authority,
        };
        if self.reuse_managed_refresh_outcome(&key, started)? {
            return Ok(());
        }
        let result = self.request_and_commit_managed_refresh(
            auth, expected, &key, refresh_permit,
        ).await;
        match &result {
            Err(RefreshTokenError::Permanent(_)) => {}
            Err(RefreshTokenError::Transient(error)) => {
                // A partial response may have advanced the refresh token but
                // not the request credential; throttle that successor as well.
                let retry_key = if error.get_ref().is_some_and(|e| e.is::<MalformedRefreshResponse>()) {
                    self.auth_cached().as_ref().and_then(ManagedRefreshKey::from_auth)
                        .filter(|current| current.lifecycle == key.lifecycle
                            && current.authority == key.authority
                            && current.tokens.access_token == key.tokens.access_token)
                        .unwrap_or(key)
                } else {
                    key
                };
                self.record_managed_refresh_outcome(retry_key, Some(error));
            }
            Ok(()) => self.record_managed_refresh_outcome(key, None),
        }
        result
    }

    async fn request_and_commit_managed_refresh(
        &self,
        auth: &CodexAuth,
        expected: AuthDotJson,
        key: &ManagedRefreshKey,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
    ) -> Result<(), RefreshTokenError> {
        let response = request_chatgpt_token_refresh(
            key.tokens.refresh_token.clone(),
            &self.state.auth_route_config,
            &key.authority,
            CHATGPT_TOKEN_REFRESH_TIMEOUT,
        ).await;
        let response = match response {
            Ok(response) => response,
            Err(OAuthRefreshRequestError::Transient(error)) => return Err(error.into()),
            Err(OAuthRefreshRequestError::Rejected { failure, predecessor_may_have_rotated }) => {
                if predecessor_may_have_rotated {
                    if self.adopt_managed_refresh_replacement(auth, &expected).await? {
                        return Ok(());
                    }
                    if failure.reason == RefreshTokenFailedReason::Exhausted {
                        // The competing writer may still be committing its
                        // response. Do not permanently poison this snapshot.
                        return Err(std::io::Error::other(
                            "issuer reported refresh-token reuse; no replacement is available yet",
                        ).into());
                    }
                }
                self.record_permanent_refresh_failure_if_unchanged(
                    auth,
                    Some(key.clone()),
                    predecessor_may_have_rotated,
                    &failure,
                );
                return Err(failure.into());
            }
        };
        if response.access_token.is_none()
            && response.refresh_token.as_ref().is_none_or(|token| token == &key.tokens.refresh_token)
        {
            return Err(malformed_refresh_response().into());
        }

        let pending = Arc::new(PendingRotation {
            auth: auth.clone(),
            expected,
            response,
        });
        *self.state.pending_rotation.lock()
            .map_err(|_| std::io::Error::other("pending rotation lock poisoned"))? = Some(pending);
        self.commit_pending_rotation(refresh_permit).await?;
        Ok(())
    }

    // Another manager or process may already have consumed this token. Only
    // adopt a stored successor from the same login, issuer and account.
    async fn adopt_managed_refresh_replacement(
        &self,
        auth: &CodexAuth,
        expected: &AuthDotJson,
    ) -> std::io::Result<bool> {
        let started = self.load_publication_revision()?;
        let storage = Arc::clone(auth.storage());
        let current = tokio::task::spawn_blocking(move || storage.read_same_lifecycle())
            .await.map_err(std::io::Error::other)??
            .ok_or_else(|| std::io::Error::other("managed credentials are no longer stored"))?;
        if same_managed_oauth_predecessor(&current, expected) {
            return Ok(false);
        }
        let (Some(tokens), Some(predecessor)) = (&current.tokens, &expected.tokens) else {
            return Err(std::io::Error::other("managed credentials changed during refresh"));
        };
        if current.oauth_context != expected.oauth_context
            || tokens.account_id != predecessor.account_id
        {
            return Err(std::io::Error::other("managed credentials changed during refresh"));
        }
        validate_chatgpt_tokens(&tokens.access_token, Some(&tokens.refresh_token))?;
        let replaced_access = tokens.access_token != predecessor.access_token
            && usable_refresh_access_token(&tokens.access_token);
        let next = CodexAuth {
            state: ChatgptAuthState::new(current),
            storage: Arc::clone(auth.storage()),
        };
        let (allow_chatgpt_login, workspaces) = self.chatgpt_login_restrictions();
        validate_auth_restrictions(allow_chatgpt_login, workspaces.as_deref(), &next).map_err(|message| std::io::Error::new(
            std::io::ErrorKind::PermissionDenied, AuthPolicyDenied(message),
        ))?;
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::check_load_publication(&cached, started)?;
        let predecessor_is_current = cached.auth.as_ref().is_some_and(|cached| {
            cached.storage.lifecycle_id() == auth.storage.lifecycle_id()
                && same_managed_oauth_predecessor(&cached.current_auth_json(), expected)
        });
        if cached.load_publications != started || !predecessor_is_current {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "authentication changed during guarded reload"));
        }
        let (changed, _) = self.publish_auth_locked(&mut cached, Some(next));
        drop(cached);
        Self::trace_auth_publication(changed);
        if replaced_access {
            Ok(true)
        } else {
            // A peer saved a new predecessor but still has the rejected
            // access token. Do not report recovered credentials.
            Err(malformed_refresh_response())
        }
    }
    // Keep an issuer's successful single-use rotation until it is committed or
    // explicitly fenced by a newer lifecycle. Never rotate its predecessor twice.
    async fn commit_pending_rotation(
        &self,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
    ) -> Result<bool, RefreshTokenError> {
        let pending = self.state
            .pending_rotation
            .lock()
            .map_err(|_| std::io::Error::other("pending rotation lock poisoned"))?
            .as_ref()
            .map(Arc::clone);
        let Some(pending) = pending else {
            return Ok(false);
        };
        let manager = Self {
            state: Arc::clone(&self.state),
        };
        let refresh_permit = Arc::clone(refresh_permit);
        // Dropping the caller detaches this task. Keep issuer serialization
        // through the conditional save and the ordinary fenced cache reload.
        tokio::spawn(async move {
            let has_usable_access_token = pending.response.access_token.is_some();
            let lifecycle = pending.auth.storage.lifecycle_id();
            let storage_permit = Arc::clone(&refresh_permit);
            let result = tokio::task::spawn_blocking(move || {
                // A blocking job can outlive even its async coordinator.
                let _storage_permit = storage_permit;
                persist_tokens(pending.auth.storage(), &pending.expected, &pending.response)
            })
            .await
            .map_err(std::io::Error::other)?;

            if result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(crate::auth::storage::is_auth_changed)
            {
                let completed = manager
                    .state
                    .pending_rotation
                    .lock()
                    .map_err(|_| std::io::Error::other("pending rotation lock poisoned"))?
                    .take();
                drop(completed);
            }
            result.map_err(|err| {
                if crate::auth::storage::is_auth_changed(&err) {
                    return err;
                }
                std::io::Error::new(
                    err.kind(),
                    format!("token rotation succeeded; local credential commit is pending: {err}"),
                )
            })?;
            manager.reload().await;
            if !has_usable_access_token {
                return Err(malformed_refresh_response().into());
            }
            let cached = manager.state.inner.read()
                .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
            Self::check_cached_auth_load(&cached)?;
            if !cached.auth.as_ref().is_some_and(|auth| {
                auth.lifecycle_id() == lifecycle
                    && auth.get_current_token_data()
                        .is_some_and(|tokens| usable_refresh_access_token(&tokens.access_token))
            }) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "refreshed credentials could not be published to the current login",
                ).into());
            }
            drop(cached);
            drop(refresh_permit);
            Ok(true)
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

