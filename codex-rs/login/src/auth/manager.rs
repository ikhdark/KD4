use chrono::Utc;
use http::StatusCode;
use serde::Serialize;
use std::env;
use std::fmt::Debug;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tracing::instrument;

use codex_agent_identity::ChatGptEnvironment;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::ForcedLoginMethod;
use codex_protocol::config_types::ModelProviderAuthInfo;

use super::access_token::CodexAccessToken;
use super::access_token::classify_codex_access_token;
use super::agent_identity::ManagedChatGptAgentIdentityBinding;
use super::agent_identity::agent_identity_authapi_base_url;
use super::agent_identity::record_matches_managed_chatgpt_binding;
use super::agent_identity::record_needs_task_registration;
use super::agent_identity::register_managed_chatgpt_agent_identity;
use super::agent_identity::require_agent_identity_authapi_base_url;
use super::agent_identity::verified_record_from_jwt;
use super::external_bearer::BearerTokenRefresher;
use super::revoke::revoke_auth_tokens;
use crate::auth::AuthHeaders;
pub use crate::auth::agent_identity::AgentIdentityAuth;
pub use crate::auth::agent_identity::AgentIdentityAuthError;
pub use crate::auth::bedrock_api_key::BedrockApiKeyAuth;
pub use crate::auth::personal_access_token::PersonalAccessTokenAuth;
pub use crate::auth::storage::AgentIdentityAuthRecord;
pub use crate::auth::storage::AgentIdentityStorage;
pub use crate::auth::storage::AuthDotJson;
pub use crate::auth::storage::AuthFileSizeError;
pub use crate::auth::storage::OAuthContext;
pub use crate::auth::storage::AuthKeyringBackendKind;
use crate::auth::storage::AuthStorageBackend;
use crate::auth::storage::create_auth_storage;
use crate::auth::storage::ephemeral_auth_entry_key;
use crate::auth::storage::same_managed_oauth_predecessor;
use crate::auth::storage::with_ephemeral_auth_entry;
use crate::auth::storage::with_ephemeral_auth_store;
use crate::auth::util::try_parse_error_message;
use crate::auth_body::BoundedAuthBodyError;
use crate::auth_body::OAUTH_ERROR_BODY_LIMIT;
use crate::auth_body::OAUTH_TOKEN_BODY_LIMIT;
use crate::auth_body::bounded_auth_response;
use crate::default_client::validate_default_client_configuration;
use crate::outbound_proxy::AuthRouteConfig;
use crate::token_data::IdTokenInfo;
use crate::token_data::TokenData;
use crate::token_data::parse_chatgpt_jwt_claims;
use crate::token_data::parse_jwt_expiration;
use crate::token_data::validate_chatgpt_tokens;
use codex_config::ManagedAuthPolicy;
use codex_config::types::AuthCredentialsStoreMode;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::auth::PlanType as InternalPlanType;
use codex_protocol::auth::RefreshTokenFailedError;
use codex_protocol::auth::RefreshTokenFailedReason;
use codex_protocol::protocol::SessionSource;
use serde_json::Value;
use thiserror::Error;

/// Authentication mechanism used by the current user.
#[derive(Debug, Clone)]
pub enum CodexAuth {
    ApiKey(ApiKeyAuth),
    Chatgpt(ChatgptAuth),
    ChatgptAuthTokens(ChatgptAuthTokens),
    Headers(AuthHeaders),
    AgentIdentity(AgentIdentityAuth),
    PersonalAccessToken(PersonalAccessTokenAuth),
    BedrockApiKey(BedrockApiKeyAuth),
}

/// Policy for resolving Agent Identity auth from a broader Codex auth snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentIdentityAuthPolicy {
    /// Use Agent Identity auth only when the current auth is already Agent Identity.
    JwtOnly,
    /// Allow managed ChatGPT auth to register or reuse Agent Identity auth.
    ChatGptAuth,
}

const AGENT_IDENTITY_BOOTSTRAP_FAILURE_COOLDOWN: Duration = Duration::from_secs(60 * 60);
const CHATGPT_TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
const MANAGED_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct CachedAgentIdentityBootstrapFailure {
    account_id: String,
    authapi_base_url: String,
    retry_at: Instant,
    error: AgentIdentityAuthError,
}

#[derive(Debug, Default)]
struct AgentIdentityBootstrapCooldown {
    failure: Option<CachedAgentIdentityBootstrapFailure>,
}

impl AgentIdentityBootstrapCooldown {
    fn error_for(
        &mut self,
        account_id: &str,
        authapi_base_url: &str,
        now: Instant,
    ) -> Option<AgentIdentityAuthError> {
        let error = self
            .failure
            .as_ref()
            .filter(|failure| {
                failure.account_id == account_id
                    && failure.authapi_base_url == authapi_base_url
                    && failure.retry_at > now
            })
            .map(|failure| failure.error.clone());
        if error.is_none() {
            self.clear();
        }
        error
    }

    fn record_failure(
        &mut self,
        account_id: String,
        authapi_base_url: String,
        error: AgentIdentityAuthError,
        now: Instant,
    ) {
        self.failure = Some(CachedAgentIdentityBootstrapFailure {
            account_id,
            authapi_base_url,
            retry_at: now + AGENT_IDENTITY_BOOTSTRAP_FAILURE_COOLDOWN,
            error,
        });
    }

    fn clear(&mut self) {
        self.failure = None;
    }
}

impl PartialEq for CodexAuth {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Headers(a), Self::Headers(b)) => a == b,
            (Self::PersonalAccessToken(a), Self::PersonalAccessToken(b)) => a == b,
            (Self::BedrockApiKey(a), Self::BedrockApiKey(b)) => a == b,
            _ => self.api_auth_mode() == other.api_auth_mode(),
        }
    }
}

#[derive(Clone)]
pub struct ApiKeyAuth {
    api_key: String,
    // Only the provider-command owner can tag its own successive bearer values.
    command_authority: Option<(Arc<AtomicU64>, u64)>,
}

impl std::fmt::Debug for ApiKeyAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeyAuth")
            .field("command_managed", &self.command_authority.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct ChatgptAuth {
    state: ChatgptAuthState,
    storage: Arc<dyn AuthStorageBackend>,
    agent_identity_commit: Arc<Mutex<()>>,
}

#[derive(Debug, Clone)]
pub struct ChatgptAuthTokens {
    state: ChatgptAuthState,
}

#[derive(Debug, Clone)]
struct ChatgptAuthState {
    auth_dot_json: Arc<Mutex<Arc<AuthDotJson>>>,
    // Refresh constructs a new state. The only in-place update adds identity
    // metadata after checking its predecessor tokens, so the expiry is stable.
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
pub const CLIENT_ID_OVERRIDE_ENV_VAR: &str = "CODEX_APP_SERVER_LOGIN_CLIENT_ID";

#[derive(Debug, Error)]
pub enum RefreshTokenError {
    #[error("{0}")]
    Permanent(#[from] RefreshTokenFailedError),
    #[error(transparent)]
    Transient(#[from] std::io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalAuthRefreshReason {
    Unauthorized,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalAuthRefreshContext {
    pub reason: ExternalAuthRefreshReason,
    pub previous_account_id: Option<String>,
}

/// Pluggable auth provider used by `AuthManager` for externally managed auth flows.
///
/// Implementations own the current auth value and any source-specific refresh mechanism.
pub trait ExternalAuth: Send + Sync {
    /// Returns the provider's current auth value.
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth>;

    /// Refreshes auth and makes the returned value current for future `resolve()` calls.
    fn refresh(&self, context: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth>;

    /// Maps a provider error into the retry policy used by configured-auth reload and recovery.
    fn classify_error(&self, error: std::io::Error) -> RefreshTokenError {
        RefreshTokenError::Transient(error)
    }
}

pub type ExternalAuthFuture<'a, T> = Pin<Box<dyn Future<Output = std::io::Result<T>> + Send + 'a>>;

#[derive(Clone)]
enum ExternalAuthSource {
    Configured(Arc<dyn ExternalAuth>),
    Runtime(Arc<dyn ExternalAuth>),
}

#[derive(Default)]
struct ExternalAuthState {
    source: Option<ExternalAuthSource>,
    generation: Arc<()>,
    mirror: Option<ExternalAuthMirror>,
}

// Compare publication identity, even if another owner saved identical bytes.
struct ExternalAuthMirror {
    key: String,
    record: Arc<AuthDotJson>,
}

impl ExternalAuthMirror {
    fn remove_if_current(
        self,
        store: &mut std::collections::HashMap<String, Arc<AuthDotJson>>,
    ) {
        if store.get(&self.key).is_some_and(|current| Arc::ptr_eq(current, &self.record)) {
            store.remove(&self.key);
        }
    }
}

impl ExternalAuthSource {
    fn provider(&self) -> Arc<dyn ExternalAuth> {
        match self {
            Self::Configured(provider) | Self::Runtime(provider) => Arc::clone(provider),
        }
    }

    fn is_runtime(&self) -> bool {
        matches!(self, Self::Runtime(_))
    }

    fn classify_provider_error(&self, error: std::io::Error) -> RefreshTokenError {
        match self {
            Self::Configured(provider) => provider.classify_error(error),
            Self::Runtime(_) => RefreshTokenError::Transient(error),
        }
    }
}

fn permanent_external_auth_error(message: impl Into<String>) -> RefreshTokenError {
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
    #[allow(clippy::too_many_arguments)]
    async fn from_auth_dot_json(
        codex_home: &Path,
        auth_dot_json: AuthDotJson,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
        chatgpt_base_url: Option<&str>,
        keyring_backend_kind: AuthKeyringBackendKind,
        agent_identity_authapi_base_url: Option<&str>,
        auth_route_config: &AuthRouteConfig,
        loaded_storage: Option<Arc<dyn AuthStorageBackend>>,
    ) -> std::io::Result<Self> {
        let auth_mode = auth_dot_json.resolved_mode();
        if auth_mode == AuthMode::ApiKey {
            let Some(api_key) = auth_dot_json.openai_api_key.as_deref() else {
                return Err(std::io::Error::other("API key auth is missing a key."));
            };
            return Ok(Self::from_api_key(api_key));
        }
        if auth_mode == AuthMode::AgentIdentity {
            let Some(agent_identity) = auth_dot_json.agent_identity.clone() else {
                return Err(std::io::Error::other(
                    "agent identity auth is missing agent identity auth material.",
                ));
            };
            let base_url = chatgpt_base_url
                .unwrap_or(ChatGptEnvironment::default().chatgpt_base_url())
                .trim_end_matches('/')
                .to_string();
            let agent_identity_authapi_base_url =
                require_agent_identity_authapi_base_url(agent_identity_authapi_base_url)?;
            match agent_identity {
                AgentIdentityStorage::Jwt(jwt) => {
                    let auth = AgentIdentityAuth::from_jwt(
                        &jwt,
                        &base_url,
                        agent_identity_authapi_base_url,
                        auth_route_config,
                    )
                    .await?;
                    return Ok(Self::AgentIdentity(auth));
                }
                AgentIdentityStorage::Record(record) => {
                    let auth = AgentIdentityAuth::from_record(
                        record,
                        agent_identity_authapi_base_url,
                        auth_route_config,
                    )
                    .await?;
                    return Ok(Self::AgentIdentity(auth));
                }
            }
        }
        if auth_mode == AuthMode::PersonalAccessToken {
            let Some(personal_access_token) = auth_dot_json.personal_access_token.as_deref() else {
                return Err(std::io::Error::other(
                    "personal access token auth is missing a personal access token.",
                ));
            };
            return Self::from_personal_access_token(personal_access_token, auth_route_config)
                .await;
        }
        if auth_mode == AuthMode::BedrockApiKey {
            let Some(auth) = auth_dot_json.bedrock_api_key else {
                return Err(std::io::Error::other(
                    "Bedrock API key auth is missing a Bedrock API key.",
                ));
            };
            return Ok(Self::BedrockApiKey(auth));
        }
        if auth_mode == AuthMode::Headers {
            return Err(std::io::Error::other(
                "externally provided auth cannot be loaded from auth storage.",
            ));
        }

        let tokens = auth_dot_json.tokens.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ChatGPT credentials are missing token data",
            )
        })?;
        validate_chatgpt_tokens(
            &tokens.access_token,
            (auth_mode == AuthMode::Chatgpt).then_some(tokens.refresh_token.as_str()),
        )?;
        let storage_mode = auth_dot_json.storage_mode(auth_credentials_store_mode);
        if let Some(context) = &auth_dot_json.oauth_context {
            context.endpoint("/oauth/token")?;
        }
        // Refresh owns a route-aware pool; a client built while loading cached
        // credentials was never used by that request or any other auth consumer.
        let state = ChatgptAuthState::new(auth_dot_json);

        match auth_mode {
            AuthMode::Chatgpt => {
                let storage = loaded_storage.unwrap_or_else(|| {
                    create_auth_storage(
                        codex_home.to_path_buf(),
                        storage_mode,
                        keyring_backend_kind,
                    )
                });
                Ok(Self::Chatgpt(ChatgptAuth {
                    state,
                    storage,
                    agent_identity_commit: Arc::new(Mutex::new(())),
                }))
            }
            AuthMode::ChatgptAuthTokens => Ok(Self::ChatgptAuthTokens(ChatgptAuthTokens { state })),
            AuthMode::ApiKey => unreachable!("api key mode is handled above"),
            AuthMode::Headers => {
                unreachable!("externally provided auth is never loaded from auth storage")
            }
            AuthMode::AgentIdentity => unreachable!("agent identity mode is handled above"),
            AuthMode::PersonalAccessToken => {
                unreachable!("personal access token mode is handled above")
            }
            AuthMode::BedrockApiKey => unreachable!("bedrock api key mode is handled above"),
        }
    }

    pub async fn from_auth_storage(
        codex_home: &Path,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
        chatgpt_base_url: Option<&str>,
        keyring_backend_kind: AuthKeyringBackendKind,
        auth_route_config: &AuthRouteConfig,
    ) -> std::io::Result<Option<Self>> {
        let agent_identity_authapi_base_url =
            agent_identity_authapi_base_url(chatgpt_base_url).ok();
        load_auth(
            codex_home,
            /*enable_codex_api_key_env*/ false,
            auth_credentials_store_mode,
            /*allowed_login_methods*/ None,
            /*forced_chatgpt_workspace_id*/ None,
            chatgpt_base_url,
            keyring_backend_kind,
            agent_identity_authapi_base_url.as_deref(),
            auth_route_config,
        )
        .await
    }

    pub async fn from_agent_identity_jwt(
        jwt: &str,
        chatgpt_base_url: Option<&str>,
        auth_route_config: &AuthRouteConfig,
    ) -> std::io::Result<Self> {
        let agent_identity_authapi_base_url = agent_identity_authapi_base_url(chatgpt_base_url)?;
        Self::from_agent_identity_jwt_with_authapi_base_url(
            jwt,
            chatgpt_base_url,
            &agent_identity_authapi_base_url,
            auth_route_config,
        )
        .await
    }

    async fn from_agent_identity_jwt_with_authapi_base_url(
        jwt: &str,
        chatgpt_base_url: Option<&str>,
        agent_identity_authapi_base_url: &str,
        auth_route_config: &AuthRouteConfig,
    ) -> std::io::Result<Self> {
        let base_url = chatgpt_base_url
            .unwrap_or(ChatGptEnvironment::default().chatgpt_base_url())
            .trim_end_matches('/')
            .to_string();
        Ok(Self::AgentIdentity(
            AgentIdentityAuth::from_jwt(
                jwt,
                &base_url,
                agent_identity_authapi_base_url,
                auth_route_config,
            )
            .await?,
        ))
    }

    pub async fn from_personal_access_token(
        access_token: &str,
        auth_route_config: &AuthRouteConfig,
    ) -> std::io::Result<Self> {
        Ok(Self::PersonalAccessToken(
            PersonalAccessTokenAuth::load(access_token, auth_route_config).await?,
        ))
    }

    /// Returns the effective backend auth mode.
    ///
    /// Externally managed ChatGPT tokens are normalized to [`AuthMode::Chatgpt`].
    pub fn auth_mode(&self) -> AuthMode {
        match self {
            Self::ApiKey(_) => AuthMode::ApiKey,
            Self::Chatgpt(_) | Self::ChatgptAuthTokens(_) => AuthMode::Chatgpt,
            Self::Headers(_) => AuthMode::Headers,
            Self::AgentIdentity(_) => AuthMode::AgentIdentity,
            Self::PersonalAccessToken(_) => AuthMode::PersonalAccessToken,
            Self::BedrockApiKey(_) => AuthMode::BedrockApiKey,
        }
    }

    /// Returns the precise kind of credentials backing this authentication.
    pub fn api_auth_mode(&self) -> AuthMode {
        match self {
            Self::ApiKey(_) => AuthMode::ApiKey,
            Self::Chatgpt(_) => AuthMode::Chatgpt,
            Self::ChatgptAuthTokens(_) => AuthMode::ChatgptAuthTokens,
            Self::Headers(_) => AuthMode::Headers,
            Self::AgentIdentity(_) => AuthMode::AgentIdentity,
            Self::PersonalAccessToken(_) => AuthMode::PersonalAccessToken,
            Self::BedrockApiKey(_) => AuthMode::BedrockApiKey,
        }
    }

    pub fn is_api_key_auth(&self) -> bool {
        self.auth_mode() == AuthMode::ApiKey
    }

    pub fn is_personal_access_token_auth(&self) -> bool {
        self.auth_mode() == AuthMode::PersonalAccessToken
    }

    pub fn is_chatgpt_auth(&self) -> bool {
        self.api_auth_mode().has_chatgpt_account()
    }

    pub fn uses_codex_backend(&self) -> bool {
        self.api_auth_mode().uses_codex_backend()
    }

    pub fn is_external_chatgpt_tokens(&self) -> bool {
        matches!(self, Self::ChatgptAuthTokens(_))
    }

    fn supports_unauthorized_recovery(&self) -> bool {
        matches!(
            self,
            Self::Chatgpt(_) | Self::ChatgptAuthTokens(_) | Self::Headers(_)
        )
    }

    /// Returns `None` if `auth_mode() != AuthMode::ApiKey`.
    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::ApiKey(auth) => Some(auth.api_key.as_str()),
            Self::Chatgpt(_)
            | Self::ChatgptAuthTokens(_)
            | Self::Headers(_)
            | Self::AgentIdentity(_)
            | Self::PersonalAccessToken(_)
            | Self::BedrockApiKey(_) => None,
        }
    }

    /// Returns `Err` if token-backed ChatGPT auth is unavailable.
    pub fn get_token_data(&self) -> Result<TokenData, std::io::Error> {
        self.with_current_auth_json(|auth| auth.tokens.clone())
            .flatten()
            .ok_or_else(|| std::io::Error::other("Token data is not available."))
    }

    /// Returns the token string used for bearer authentication.
    pub fn get_token(&self) -> Result<String, std::io::Error> {
        match self {
            Self::ApiKey(auth) => Ok(auth.api_key.clone()),
            Self::Chatgpt(_) | Self::ChatgptAuthTokens(_) => {
                self.with_current_auth_json(|auth| {
                    auth.tokens.as_ref().map(|tokens| tokens.access_token.clone())
                })
                .flatten()
                .ok_or_else(|| std::io::Error::other("Token data is not available."))
            }
            Self::AgentIdentity(_) => Err(std::io::Error::other(
                "agent identity auth does not expose a bearer token",
            )),
            Self::Headers(_) => Err(std::io::Error::other(
                "header auth does not expose a bearer token",
            )),
            Self::PersonalAccessToken(auth) => Ok(auth.access_token().to_string()),
            Self::BedrockApiKey(_) => Err(std::io::Error::other(
                "Bedrock API key auth does not expose a Codex bearer token",
            )),
        }
    }

    /// Returns `None` if Codex backend auth does not expose an account id.
    pub fn get_account_id(&self) -> Option<String> {
        match self {
            Self::Headers(_) => None,
            Self::AgentIdentity(auth) => Some(auth.account_id().to_string()),
            Self::PersonalAccessToken(auth) => Some(auth.account_id().to_string()),
            _ => self.with_current_token_data(|t| t.account_id.clone()).flatten(),
        }
    }

    /// Local credential lifecycle, stable across refresh but not replacement login.
    pub fn lifecycle_id(&self) -> Option<String> {
        match self {
            Self::Chatgpt(auth) => auth.storage.lifecycle_id(),
            _ => None,
        }
    }

    /// Returns false if Codex backend auth omits the FedRAMP claim.
    pub fn is_fedramp_account(&self) -> bool {
        match self {
            Self::Headers(_) => false,
            Self::AgentIdentity(auth) => auth.is_fedramp_account(),
            Self::PersonalAccessToken(auth) => auth.is_fedramp_account(),
            _ => self
                .with_current_token_data(|t| t.id_token.is_fedramp_account())
                .unwrap_or(false),
        }
    }

    /// Returns `None` if Codex backend auth does not expose an account email.
    pub fn get_account_email(&self) -> Option<String> {
        match self {
            Self::Headers(_) => None,
            Self::AgentIdentity(auth) => auth.email().map(str::to_string),
            Self::PersonalAccessToken(auth) => auth.email().map(str::to_string),
            _ => self.with_current_token_data(|t| t.id_token.email.clone()).flatten(),
        }
    }

    /// Returns `None` if Codex backend auth does not expose a ChatGPT user id.
    pub fn get_chatgpt_user_id(&self) -> Option<String> {
        match self {
            Self::Headers(_) => None,
            Self::AgentIdentity(auth) => Some(auth.chatgpt_user_id().to_string()),
            Self::PersonalAccessToken(auth) => Some(auth.chatgpt_user_id().to_string()),
            _ => self
                .with_current_token_data(|t| t.id_token.chatgpt_user_id.clone())
                .flatten(),
        }
    }

    /// Account-facing plan classification derived from the current auth.
    /// Returns a high-level `AccountPlanType` (e.g., Free/Plus/Pro/Team/…)
    /// for UI or product decisions based on the user's subscription.
    pub fn account_plan_type(&self) -> Option<AccountPlanType> {
        if matches!(self, Self::Headers(_)) {
            return None;
        }
        if let Self::AgentIdentity(auth) = self {
            return Some(auth.plan_type());
        }
        if let Self::PersonalAccessToken(auth) = self {
            return Some(auth.plan_type());
        }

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

    /// Returns `None` if token-backed ChatGPT auth is unavailable.
    fn get_current_auth_json(&self) -> Option<AuthDotJson> {
        self.with_current_auth_json(Clone::clone)
    }

    fn auth_json_snapshot(&self) -> Option<Arc<AuthDotJson>> {
        let state = match self {
            Self::Chatgpt(auth) => &auth.state,
            Self::ChatgptAuthTokens(auth) => &auth.state,
            Self::ApiKey(_)
            | Self::Headers(_)
            | Self::AgentIdentity(_)
            | Self::PersonalAccessToken(_)
            | Self::BedrockApiKey(_) => return None,
        };
        Some(state.snapshot())
    }

    fn with_current_auth_json<T>(&self, read: impl FnOnce(&AuthDotJson) -> T) -> Option<T> {
        self.auth_json_snapshot().as_deref().map(read)
    }

    fn with_current_token_data<T>(&self, read: impl FnOnce(&TokenData) -> T) -> Option<T> {
        self.with_current_auth_json(|auth| auth.tokens.as_ref().map(read))
            .flatten()
    }

    /// Returns `None` if token-backed ChatGPT auth is unavailable.
    fn get_current_token_data(&self) -> Option<TokenData> {
        self.with_current_token_data(Clone::clone)
    }

    fn stored_managed_chatgpt_agent_identity_record(
        &self,
        account_id: &str,
    ) -> Option<AgentIdentityAuthRecord> {
        self.get_current_auth_json()
            .and_then(|auth| auth.agent_identity)
            .and_then(|identity| identity.as_record().cloned())
            .filter(|identity| identity.account_id == account_id)
    }

    async fn persist_managed_chatgpt_agent_identity_record(
        &self,
        record: AgentIdentityAuthRecord,
        expected_tokens: &TokenData,
        bootstrap_permit: &Arc<OwnedSemaphorePermit>,
    ) -> std::io::Result<()> {
        if let Self::Chatgpt(chatgpt_auth) = self {
            let auth = chatgpt_auth.clone();
            let expected_tokens = expected_tokens.clone();
            let permit = Arc::clone(bootstrap_permit);
            tokio::task::spawn_blocking(move || {
                // Cancellation of the waiter must not expose a new bootstrap
                // until the admitted storage comparison and publication finish.
                let _permit = permit;
                auth.persist_agent_identity_record(record, &expected_tokens)
            })
            .await
            .map_err(std::io::Error::other)??;
        }
        Ok(())
    }

    async fn agent_identity_auth(
        &self,
        policy: AgentIdentityAuthPolicy,
        agent_identity_authapi_base_url: Option<&str>,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        auth_route_config: &AuthRouteConfig,
        session_source: SessionSource,
        bootstrap_permit: Option<&Arc<OwnedSemaphorePermit>>,
    ) -> std::io::Result<Option<AgentIdentityAuth>> {
        match self {
            Self::AgentIdentity(auth) => Ok(Some(auth.clone())),
            Self::ApiKey(_)
            | Self::ChatgptAuthTokens(_)
            | Self::Headers(_)
            | Self::PersonalAccessToken(_)
            | Self::BedrockApiKey(_) => Ok(None),
            Self::Chatgpt(_) => {
                if policy == AgentIdentityAuthPolicy::JwtOnly {
                    return Ok(None);
                }
                self.ensure_managed_chatgpt_agent_identity(
                    require_agent_identity_authapi_base_url(agent_identity_authapi_base_url)?,
                    forced_chatgpt_workspace_id,
                    auth_route_config,
                    session_source,
                    bootstrap_permit.ok_or_else(|| std::io::Error::other("identity bootstrap was not admitted"))?,
                )
                .await
                .map(Some)
            }
        }
    }

    async fn ensure_managed_chatgpt_agent_identity(
        &self,
        agent_identity_authapi_base_url: &str,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        auth_route_config: &AuthRouteConfig,
        session_source: SessionSource,
        bootstrap_permit: &Arc<OwnedSemaphorePermit>,
    ) -> std::io::Result<AgentIdentityAuth> {
        let expected_tokens = self.get_token_data()?;
        let binding =
            ManagedChatGptAgentIdentityBinding::from_auth(self, forced_chatgpt_workspace_id)
                .ok_or_else(|| std::io::Error::other("ChatGPT auth is unavailable"))?;
        if self.get_token_data()? != expected_tokens {
            return Err(std::io::Error::other("authentication changed before identity bootstrap"));
        }

        let mut record = match self.stored_managed_chatgpt_agent_identity_record(&binding.account_id) {
            Some(mut record) if record_matches_managed_chatgpt_binding(
                &record, &binding, agent_identity_authapi_base_url,
            ) => {
                // Signing identity is durable; entitlement and routing claims are not.
                record.email = binding.email;
                record.plan_type = binding.plan_type;
                record.chatgpt_account_is_fedramp = binding.chatgpt_account_is_fedramp;
                record
            }
            _ => register_managed_chatgpt_agent_identity(
                binding, agent_identity_authapi_base_url, session_source, auth_route_config,
            ).await?,
        };
        // Save runtime/key material before the second network stage. Retry can
        // then resume the missing task without registering another runtime.
        self.persist_managed_chatgpt_agent_identity_record(record.clone(), &expected_tokens, bootstrap_permit)
            .await?;
        let needs_task = record_needs_task_registration(&record);
        let auth = AgentIdentityAuth::from_record(
            record, agent_identity_authapi_base_url, auth_route_config,
        ).await?;
        // Recheck even when the task already existed: never return authority for
        // an account replaced while bootstrap was in flight.
        if needs_task {
            record = auth.record().clone();
            self.persist_managed_chatgpt_agent_identity_record(record, &expected_tokens, bootstrap_permit)
                .await?;
        }
        Ok(auth)
    }


    /// Constructs in-memory ChatGPT auth from externally managed tokens.
    pub fn from_external_chatgpt_tokens(
        access_token: &str,
        chatgpt_account_id: &str,
        chatgpt_plan_type: Option<&str>,
    ) -> std::io::Result<Self> {
        let auth_dot_json = AuthDotJson::from_external_access_token(
            access_token,
            chatgpt_account_id,
            chatgpt_plan_type,
        )?;
        // Keep the constructor's configuration errors current without creating
        // an unused request client. The request owner will build its own client.
        validate_default_client_configuration().map_err(std::io::Error::other)?;
        let state = ChatgptAuthState::new(auth_dot_json);
        Ok(Self::ChatgptAuthTokens(ChatgptAuthTokens { state }))
    }

    pub fn from_api_key(api_key: &str) -> Self {
        Self::ApiKey(ApiKeyAuth {
            api_key: api_key.to_owned(),
            command_authority: None,
        })
    }

    pub(super) fn from_command_bearer(
        api_key: &str,
        authority: &Arc<AtomicU64>,
        acquisition: u64,
    ) -> Self {
        Self::ApiKey(ApiKeyAuth {
            api_key: api_key.to_owned(),
            command_authority: Some((Arc::clone(authority), acquisition)),
        })
    }

    fn check_command_bearer_acquisition(&self) -> std::io::Result<()> {
        if let Self::ApiKey(auth) = self
            && let Some((authority, generation)) = &auth.command_authority
            && authority.load(Ordering::Acquire) != *generation
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "provider command credentials have been superseded",
            ));
        }
        Ok(())
    }
}

impl ManagedChatGptAgentIdentityBinding {
    fn from_auth(auth: &CodexAuth, forced_workspace_id: Option<Vec<String>>) -> Option<Self> {
        if !auth.is_chatgpt_auth() {
            return None;
        }

        let token_data = auth.get_token_data().ok()?;
        let forced_workspace_id =
            forced_workspace_id
                .as_deref()
                .and_then(|workspace_ids| match workspace_ids {
                    [workspace_id] if !workspace_id.is_empty() => Some(workspace_id.clone()),
                    _ => None,
                });
        let account_id = forced_workspace_id
            .or(token_data
                .account_id
                .clone()
                .filter(|value| !value.is_empty()))
            .or(token_data.id_token.chatgpt_account_id.clone())?;
        let chatgpt_user_id = token_data
            .id_token
            .chatgpt_user_id
            .clone()
            .filter(|value| !value.is_empty())?;

        Some(Self {
            account_id,
            chatgpt_user_id,
            email: token_data.id_token.email.clone(),
            plan_type: auth.account_plan_type().unwrap_or(AccountPlanType::Unknown),
            chatgpt_account_is_fedramp: auth.is_fedramp_account(),
            access_token: token_data.access_token,
        })
    }
}

impl ChatgptAuth {
    fn current_auth_json(&self) -> Option<AuthDotJson> {
        Some(self.state.snapshot().as_ref().clone())
    }

    fn storage(&self) -> &Arc<dyn AuthStorageBackend> {
        &self.storage
    }

    fn persist_agent_identity_record(
        &self,
        record: AgentIdentityAuthRecord,
        expected_tokens: &TokenData,
    ) -> std::io::Result<()> {
        let _commit = self.agent_identity_commit
            .lock()
            .map_err(|_| std::io::Error::other("failed to lock agent identity commit"))?;
        persist_agent_identity_record(&self.state.auth_dot_json, &self.storage, record, expected_tokens)
    }
}

fn persist_agent_identity_record(
    auth_dot_json: &Mutex<Arc<AuthDotJson>>,
    storage: &Arc<dyn AuthStorageBackend>,
    record: AgentIdentityAuthRecord,
    expected_tokens: &TokenData,
) -> std::io::Result<()> {
    let expected = auth_dot_json
        .lock()
        .map_err(|_| std::io::Error::other("failed to lock auth state"))?
        .clone();
    let mut auth = expected.as_ref().clone();
    if auth.resolved_mode() != AuthMode::Chatgpt
        || auth.tokens.as_ref() != Some(expected_tokens)
    {
        return Err(std::io::Error::other("authentication changed during identity bootstrap"));
    }
    auth.agent_identity = Some(AgentIdentityStorage::Record(record));
    storage.save_if_unchanged(Some(expected.as_ref()), &auth)?;
    // This is the only writer to an existing snapshot. The caller holds the
    // per-snapshot writer lock, so readers see either complete committed value.
    *auth_dot_json
        .lock()
        .map_err(|_| std::io::Error::other("failed to lock auth state"))? = Arc::new(auth);
    Ok(())
}

pub const OPENAI_API_KEY_ENV_VAR: &str = "OPENAI_API_KEY";
pub const CODEX_API_KEY_ENV_VAR: &str = "CODEX_API_KEY";
pub const CODEX_ACCESS_TOKEN_ENV_VAR: &str = "CODEX_ACCESS_TOKEN";

pub fn read_openai_api_key_from_env() -> Option<String> {
    env::var(OPENAI_API_KEY_ENV_VAR)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn read_codex_api_key_from_env() -> Option<String> {
    read_non_empty_env_var(CODEX_API_KEY_ENV_VAR)
}

pub fn read_codex_access_token_from_env() -> Option<String> {
    read_non_empty_env_var(CODEX_ACCESS_TOKEN_ENV_VAR)
}

fn read_non_empty_env_var(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Delete the auth.json file inside `codex_home` if it exists. Returns `Ok(true)`
/// if a file was removed, `Ok(false)` if no auth file was present.
pub fn logout(
    codex_home: &Path,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> std::io::Result<bool> {
    let storage = create_auth_storage(
        codex_home.to_path_buf(),
        auth_credentials_store_mode,
        keyring_backend_kind,
    );
    storage.delete()
}

pub async fn logout_with_revoke(
    codex_home: &Path,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<bool> {
    let snapshot = PreparedAuthLogout::capture_async(
        codex_home,
        auth_credentials_store_mode,
        keyring_backend_kind,
    )
    .await?;
    if let Err(err) = revoke_auth_tokens(snapshot.managed_auth(), auth_route_config).await {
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
    stores: Vec<(Arc<dyn AuthStorageBackend>, Option<AuthDotJson>)>,
}

impl PreparedAuthLogout {
    async fn capture_async(
        codex_home: &Path,
        mode: AuthCredentialsStoreMode,
        keyring: AuthKeyringBackendKind,
    ) -> std::io::Result<Self> {
        let home = codex_home.to_path_buf();
        tokio::task::spawn_blocking(move || Self::capture(&home, mode, keyring))
            .await
            .map_err(std::io::Error::other)?
    }

    fn capture(
        codex_home: &Path,
        mode: AuthCredentialsStoreMode,
        keyring: AuthKeyringBackendKind,
    ) -> std::io::Result<Self> {
        let managed = create_auth_storage(codex_home.to_path_buf(), mode, keyring);
        let auth = managed.load_for_logout()?;
        let mut stores = vec![(managed, auth)];
        if mode != AuthCredentialsStoreMode::Ephemeral {
            let ephemeral = create_auth_storage(
                codex_home.to_path_buf(),
                AuthCredentialsStoreMode::Ephemeral,
                keyring,
            );
            let auth = ephemeral.load()?;
            stores.push((ephemeral, auth));
        }
        Ok(Self { stores })
    }

    fn managed_auth(&self) -> Option<&AuthDotJson> {
        self.stores.first().and_then(|(_, auth)| auth.as_ref())
    }

    fn managed_lifecycle(&self) -> Option<String> {
        self.stores.first().and_then(|(storage, _)| storage.lifecycle_id())
    }

    fn retire(&self) -> std::io::Result<(bool, bool)> {
        let started = tracing::enabled!(target: "codex_login::desktop_benchmark", tracing::Level::DEBUG)
            .then(Instant::now);
        let storage_count = self.stores.len();
        let mut removed = false;
        let mut changed = false;
        for (storage, auth) in &self.stores {
            match storage.delete_if_lifecycle_unchanged(auth.as_ref()) {
                Ok(value) => removed |= value,
                // Replacement logins, even with identical credentials, belong
                // to a newer lifecycle and must survive this logout.
                Err(err) if crate::auth::storage::is_auth_changed(&err) => changed = true,
                Err(err) => return Err(err),
            }
        }
        if let Some(started) = started {
            tracing::debug!(target: "codex_login::desktop_benchmark",
                kdr_desktop_event = "credential_retirement", storage_count,
                removed, changed, elapsed_us = started.elapsed().as_micros() as u64);
        }
        Ok((removed, changed))
    }
}

/// Writes an `auth.json` that contains only the API key.
pub fn login_with_api_key(
    codex_home: &Path,
    api_key: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> std::io::Result<()> {
    let auth_dot_json = AuthDotJson {
        oauth_context: None,
        auth_mode: Some(AuthMode::ApiKey),
        openai_api_key: Some(api_key.to_string()),
        tokens: None,
        last_refresh: None,
        agent_identity: None,
        personal_access_token: None,
        bedrock_api_key: None,
    };
    save_auth(
        codex_home,
        &auth_dot_json,
        auth_credentials_store_mode,
        keyring_backend_kind,
    )
}

/// Writes an `auth.json` that contains only the access token.
pub async fn login_with_access_token(
    codex_home: &Path,
    access_token: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    forced_chatgpt_workspace_id: Option<&[String]>,
    chatgpt_base_url: Option<&str>,
    keyring_backend_kind: AuthKeyringBackendKind,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<()> {
    let auth_dot_json = match classify_codex_access_token(access_token) {
        CodexAccessToken::PersonalAccessToken(access_token) => {
            let auth = PersonalAccessTokenAuth::load(access_token, auth_route_config).await?;
            ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, auth.account_id())?;
            AuthDotJson {
                oauth_context: None,
                // Infer PAT auth from the credential field so older Codex builds can still
                // deserialize auth.json after a rollback.
                auth_mode: None,
                openai_api_key: None,
                tokens: None,
                last_refresh: None,
                agent_identity: None,
                personal_access_token: Some(access_token.to_string()),
                bedrock_api_key: None,
            }
        }
        CodexAccessToken::AgentIdentityJwt(jwt) => {
            let record = AgentIdentityAuthRecord::from_agent_identity_jwt(jwt)?;
            ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, &record.account_id)?;
            let base_url = chatgpt_base_url
                .unwrap_or(ChatGptEnvironment::default().chatgpt_base_url())
                .trim_end_matches('/')
                .to_string();
            verified_record_from_jwt(jwt, &base_url, auth_route_config).await?;
            AuthDotJson {
                oauth_context: None,
                auth_mode: Some(AuthMode::AgentIdentity),
                openai_api_key: None,
                tokens: None,
                last_refresh: None,
                agent_identity: Some(AgentIdentityStorage::Jwt(jwt.to_string())),
                personal_access_token: None,
                bedrock_api_key: None,
            }
        }
    };
    let codex_home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        save_auth(
            &codex_home,
            &auth_dot_json,
            auth_credentials_store_mode,
            keyring_backend_kind,
        )
    })
    .await
    .map_err(std::io::Error::other)?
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

#[derive(Debug, Error)]
#[error(transparent)]
struct RuntimeAuthUnavailable(std::io::Error);

fn is_auth_policy_denial(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<AuthPolicyDenied>())
}

fn ensure_auth_workspace_allowed(
    expected_workspace_ids: Option<&[String]>,
    account_id: &str,
) -> std::io::Result<()> {
    crate::server::ensure_workspace_account_allowed(expected_workspace_ids, account_id).map_err(
        |message| {
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, AuthPolicyDenied(message))
        },
    )
}

fn ensure_agent_identity_workspace_allowed(
    expected_workspace_ids: Option<&[String]>,
    agent_identity: &AgentIdentityStorage,
) -> std::io::Result<()> {
    let Some(expected_workspace_ids) = expected_workspace_ids else {
        return Ok(());
    };

    match agent_identity {
        AgentIdentityStorage::Jwt(jwt) => {
            let record = AgentIdentityAuthRecord::from_agent_identity_jwt(jwt)?;
            ensure_auth_workspace_allowed(Some(expected_workspace_ids), &record.account_id)
        }
        AgentIdentityStorage::Record(record) => {
            ensure_auth_workspace_allowed(Some(expected_workspace_ids), &record.account_id)
        }
    }
}

/// Writes an in-memory auth payload for externally managed ChatGPT tokens.
pub fn login_with_chatgpt_auth_tokens(
    codex_home: &Path,
    access_token: &str,
    chatgpt_account_id: &str,
    chatgpt_plan_type: Option<&str>,
) -> std::io::Result<()> {
    let auth_dot_json = AuthDotJson::from_external_access_token(
        access_token,
        chatgpt_account_id,
        chatgpt_plan_type,
    )?;
    save_auth(
        codex_home,
        &auth_dot_json,
        AuthCredentialsStoreMode::Ephemeral,
        AuthKeyringBackendKind::default(),
    )
}

/// Persist the provided auth payload using the specified backend.
#[derive(Debug)]
pub(crate) struct PreparedAuthCommit {
    storage: Arc<dyn AuthStorageBackend>,
}

impl PreparedAuthCommit {
    pub(crate) fn new(
        home: &Path,
        mode: AuthCredentialsStoreMode,
        backend: AuthKeyringBackendKind,
    ) -> std::io::Result<Self> {
        let storage = create_auth_storage(home.to_path_buf(), mode, backend);
        // Explicit login must be able to replace malformed old credential data.
        // Capture authority generation without interpreting the old secret.
        storage.prepare_replacement()?;
        Ok(Self { storage })
    }

    pub(crate) fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.storage.replace_if_unchanged(auth)
    }
}

pub fn save_auth(
    codex_home: &Path,
    auth: &AuthDotJson,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> std::io::Result<()> {
    let storage = create_auth_storage(
        codex_home.to_path_buf(),
        auth_credentials_store_mode,
        keyring_backend_kind,
    );
    storage.save(auth)
}

/// Load the raw stored auth payload without applying environment overrides.
///
/// Returns `None` when no credentials are stored. Prefer `AuthManager` for
/// ordinary production reads; this helper is for tests and write-side
/// maintenance that must inspect the exact payload in storage.
pub fn load_auth_dot_json(
    codex_home: &Path,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> std::io::Result<Option<AuthDotJson>> {
    let storage = create_auth_storage(
        codex_home.to_path_buf(),
        auth_credentials_store_mode,
        keyring_backend_kind,
    );
    storage.load()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfig {
    pub codex_home: PathBuf,
    pub auth_credentials_store_mode: AuthCredentialsStoreMode,
    pub keyring_backend_kind: AuthKeyringBackendKind,
    pub forced_login_method: Option<ForcedLoginMethod>,
    pub chatgpt_base_url: Option<String>,
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,
    pub managed_auth_policy: ManagedAuthPolicy,
    pub auth_route_config: AuthRouteConfig,
}

impl AuthConfig {
    /// Capture the complete construction inputs without loading credentials.
    pub fn from_config(config: &impl AuthManagerConfig) -> Self {
        Self {
            codex_home: config.codex_home(),
            auth_credentials_store_mode: config.cli_auth_credentials_store_mode(),
            keyring_backend_kind: config.auth_keyring_backend_kind(),
            forced_login_method: config.forced_login_method(),
            chatgpt_base_url: Some(config.chatgpt_base_url()),
            forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id(),
            managed_auth_policy: config.managed_auth_policy(),
            auth_route_config: config.auth_route_config(),
        }
    }

    pub fn is_login_method_allowed(&self, method: ForcedLoginMethod) -> bool {
        self.managed_auth_policy.allows_login_method(
            method,
            self.forced_login_method,
            self.forced_chatgpt_workspace_id.as_deref(),
        )
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        self.managed_auth_policy
            .effective_chatgpt_workspaces(self.forced_chatgpt_workspace_id.as_deref())
    }

    pub fn validate(&self) -> std::io::Result<()> {
        if self.is_login_method_allowed(ForcedLoginMethod::Api)
            || self.is_login_method_allowed(ForcedLoginMethod::Chatgpt)
        {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "authentication requirements do not permit any usable login method",
            ))
        }
    }

    pub fn allows_auth(&self, auth: &CodexAuth) -> bool {
        let allowed_login_methods = self.allowed_login_methods();
        let workspaces = self.effective_chatgpt_workspaces();
        validate_auth_restrictions(Some(&allowed_login_methods), workspaces.as_deref(), auth)
            .is_ok()
    }

    pub async fn load_auth(
        &self,
        enable_codex_api_key_env: bool,
    ) -> std::io::Result<Option<CodexAuth>> {
        let allowed_login_methods = self.allowed_login_methods();
        let workspaces = self.effective_chatgpt_workspaces();
        let agent_identity_authapi_base_url =
            agent_identity_authapi_base_url(self.chatgpt_base_url.as_deref()).ok();
        let auth = load_auth(
            &self.codex_home,
            enable_codex_api_key_env,
            self.auth_credentials_store_mode,
            Some(&allowed_login_methods),
            workspaces.as_deref(),
            self.chatgpt_base_url.as_deref(),
            self.keyring_backend_kind,
            agent_identity_authapi_base_url.as_deref(),
            &self.auth_route_config,
        )
        .await?;
        Ok(auth.filter(|auth| self.allows_auth(auth)))
    }

    fn allowed_login_methods(&self) -> Vec<ForcedLoginMethod> {
        self.managed_auth_policy.allowed_login_methods(
            self.forced_login_method,
            self.forced_chatgpt_workspace_id.as_deref(),
        )
    }
}

fn auth_mode_is_allowed(
    allowed_login_methods: Option<&[ForcedLoginMethod]>,
    mode: AuthMode,
) -> bool {
    let method = if mode.uses_codex_backend() {
        ForcedLoginMethod::Chatgpt
    } else {
        ForcedLoginMethod::Api
    };
    allowed_login_methods.is_none_or(|allowed| allowed.contains(&method))
}

fn validate_auth_restrictions(
    allowed_login_methods: Option<&[ForcedLoginMethod]>,
    expected_workspaces: Option<&[String]>,
    auth: &CodexAuth,
) -> Result<(), String> {
    if !auth_mode_is_allowed(allowed_login_methods, auth.auth_mode()) {
        return Err(match allowed_login_methods {
            Some(methods) if methods.contains(&ForcedLoginMethod::Api) => {
                "API key login is required".to_string()
            }
            Some(_) => "ChatGPT login is required".to_string(),
            None => unreachable!("unrestricted login methods accept every auth mode"),
        });
    }

    let Some(expected_workspaces) = expected_workspaces else {
        return Ok(());
    };
    if matches!(
        auth,
        CodexAuth::ApiKey(_) | CodexAuth::Headers(_) | CodexAuth::BedrockApiKey(_)
    ) {
        return Ok(());
    }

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

/// Enforces configured login restrictions using auth-owned HTTP settings.
pub async fn enforce_login_restrictions(config: &AuthConfig) -> std::io::Result<()> {
    let agent_identity_authapi_base_url =
        agent_identity_authapi_base_url(config.chatgpt_base_url.as_deref()).ok();
    enforce_login_restrictions_with_agent_identity_authapi_base_url(
        config,
        agent_identity_authapi_base_url.as_deref(),
    )
    .await
}

async fn enforce_login_restrictions_with_agent_identity_authapi_base_url(
    config: &AuthConfig,
    agent_identity_authapi_base_url: Option<&str>,
) -> std::io::Result<()> {
    // Managed-only restrictions are enforced by AuthManager.
    if config.forced_login_method.is_none() && config.forced_chatgpt_workspace_id.is_none() {
        return Ok(());
    }

    let Some(auth) = load_auth(
        &config.codex_home,
        /*enable_codex_api_key_env*/ true,
        config.auth_credentials_store_mode,
        /*allowed_login_methods*/ None,
        /*forced_chatgpt_workspace_id*/ None,
        config.chatgpt_base_url.as_deref(),
        config.keyring_backend_kind,
        agent_identity_authapi_base_url,
        &config.auth_route_config,
    )
    .await?
    else {
        return Ok(());
    };

    let methods = config.forced_login_method.map(|method| [method]);
    // This check may select an environment credential, and the selected auth
    // does not prove ownership of any other store. Deny use, not storage.
    validate_auth_restrictions(
        methods.as_ref().map(|methods| methods.as_slice()),
        config.forced_chatgpt_workspace_id.as_deref(),
        &auth,
    )
    .map_err(|message| std::io::Error::new(std::io::ErrorKind::PermissionDenied, message))
}

async fn load_stored_auth(
    codex_home: &Path,
    mode: AuthCredentialsStoreMode,
    keyring: AuthKeyringBackendKind,
) -> std::io::Result<(Arc<dyn AuthStorageBackend>, Option<AuthDotJson>)> {
    let home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let storage = create_auth_storage(home, mode, keyring);
        let auth = storage.load()?;
        Ok((storage, auth))
    })
    .await
    .map_err(std::io::Error::other)?
}

#[allow(clippy::too_many_arguments)]
async fn load_auth(
    codex_home: &Path,
    enable_codex_api_key_env: bool,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    allowed_login_methods: Option<&[ForcedLoginMethod]>,
    forced_chatgpt_workspace_id: Option<&[String]>,
    chatgpt_base_url: Option<&str>,
    keyring_backend_kind: AuthKeyringBackendKind,
    agent_identity_authapi_base_url: Option<&str>,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<Option<CodexAuth>> {
    // API key via env var takes precedence over any other auth method.
    if enable_codex_api_key_env
        && auth_mode_is_allowed(allowed_login_methods, AuthMode::ApiKey)
        && let Some(api_key) = read_codex_api_key_from_env()
    {
        return Ok(Some(CodexAuth::from_api_key(api_key.as_str())));
    }

    // External ChatGPT auth tokens live in the in-memory (ephemeral) store. Always check this
    // first so external auth takes precedence over any persisted credentials.
    let (ephemeral_storage, ephemeral_auth) = load_stored_auth(
        codex_home,
        AuthCredentialsStoreMode::Ephemeral,
        AuthKeyringBackendKind::default(),
    )
    .await?;
    if let Some(auth_dot_json) = ephemeral_auth
        && auth_mode_is_allowed(allowed_login_methods, auth_dot_json.resolved_mode())
    {
        if let Some(agent_identity) = auth_dot_json.agent_identity.as_ref() {
            ensure_agent_identity_workspace_allowed(forced_chatgpt_workspace_id, agent_identity)?;
        }
        let auth = CodexAuth::from_auth_dot_json(
            codex_home,
            auth_dot_json,
            AuthCredentialsStoreMode::Ephemeral,
            chatgpt_base_url,
            keyring_backend_kind,
            agent_identity_authapi_base_url,
            auth_route_config,
            Some(ephemeral_storage),
        )
        .await?;
        if let CodexAuth::PersonalAccessToken(auth) = &auth {
            ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, auth.account_id())?;
        }
        return Ok(Some(auth));
    }

    if auth_mode_is_allowed(allowed_login_methods, AuthMode::AgentIdentity)
        && let Some(access_token) = read_codex_access_token_from_env()
    {
        return match classify_codex_access_token(&access_token) {
            CodexAccessToken::PersonalAccessToken(access_token) => {
                let auth = PersonalAccessTokenAuth::load(access_token, auth_route_config).await?;
                ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, auth.account_id())?;
                Ok(Some(CodexAuth::PersonalAccessToken(auth)))
            }
            CodexAccessToken::AgentIdentityJwt(jwt) => {
                let record = AgentIdentityAuthRecord::from_agent_identity_jwt(jwt)?;
                ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, &record.account_id)?;
                CodexAuth::from_agent_identity_jwt_with_authapi_base_url(
                    jwt,
                    chatgpt_base_url,
                    require_agent_identity_authapi_base_url(agent_identity_authapi_base_url)?,
                    auth_route_config,
                )
            }
            .await
            .map(Some),
        };
    }

    // If the caller explicitly requested ephemeral auth, there is no persisted fallback.
    if auth_credentials_store_mode == AuthCredentialsStoreMode::Ephemeral {
        return Ok(None);
    }

    // Fall back to the configured persistent store (file/keyring/auto) for managed auth.
    let (storage, stored_auth) = load_stored_auth(
        codex_home,
        auth_credentials_store_mode,
        keyring_backend_kind,
    )
    .await?;
    let auth_dot_json = match stored_auth {
        Some(auth) => auth,
        None => return Ok(None),
    };
    if !auth_mode_is_allowed(allowed_login_methods, auth_dot_json.resolved_mode()) {
        return Ok(None);
    }
    if let Some(agent_identity) = auth_dot_json.agent_identity.as_ref() {
        ensure_agent_identity_workspace_allowed(forced_chatgpt_workspace_id, agent_identity)?;
    }

    let auth = CodexAuth::from_auth_dot_json(
        codex_home,
        auth_dot_json,
        auth_credentials_store_mode,
        chatgpt_base_url,
        keyring_backend_kind,
        agent_identity_authapi_base_url,
        auth_route_config,
        Some(storage),
    )
    .await?;
    if let CodexAuth::PersonalAccessToken(auth) = &auth {
        ensure_auth_workspace_allowed(forced_chatgpt_workspace_id, auth.account_id())?;
    }
    Ok(Some(auth))
}

fn persist_tokens(
    storage: &Arc<dyn AuthStorageBackend>,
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
                client_id: oauth_client_id(),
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

pub fn oauth_client_id() -> String {
    std::env::var(CLIENT_ID_OVERRIDE_ENV_VAR)
        .ok()
        .filter(|client_id| !client_id.trim().is_empty())
        .unwrap_or_else(|| CLIENT_ID.to_string())
}

fn refresh_token_endpoint() -> String {
    std::env::var(REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR)
        .unwrap_or_else(|_| REFRESH_TOKEN_URL.to_string())
}

impl AuthDotJson {
    fn from_external_access_token(
        access_token: &str,
        chatgpt_account_id: &str,
        chatgpt_plan_type: Option<&str>,
    ) -> std::io::Result<Self> {
        validate_chatgpt_tokens(access_token, /*required_refresh_token*/ None)?;
        let mut token_info =
            parse_chatgpt_jwt_claims(access_token).map_err(std::io::Error::other)?;
        if chatgpt_account_id.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "external ChatGPT account ID must not be blank",
            ));
        }
        token_info.chatgpt_account_id = Some(chatgpt_account_id.to_string());
        token_info.chatgpt_plan_type = chatgpt_plan_type
            .map(InternalPlanType::from_raw_value)
            .or(token_info.chatgpt_plan_type)
            .or(Some(InternalPlanType::Unknown("unknown".to_string())));
        let tokens = TokenData {
            id_token: token_info,
            access_token: access_token.to_string(),
            refresh_token: String::new(),
            account_id: Some(chatgpt_account_id.to_string()),
        };

        Ok(Self {
            oauth_context: None,
            auth_mode: Some(AuthMode::ChatgptAuthTokens),
            openai_api_key: None,
            tokens: Some(tokens),
            last_refresh: Some(Utc::now()),
            agent_identity: None,
            personal_access_token: None,
            bedrock_api_key: None,
        })
    }

    pub fn resolved_mode(&self) -> AuthMode {
        if let Some(mode) = self.auth_mode {
            return mode;
        }
        if self.personal_access_token.is_some() {
            return AuthMode::PersonalAccessToken;
        }
        if self.bedrock_api_key.is_some() {
            return AuthMode::BedrockApiKey;
        }
        if self.openai_api_key.is_some() {
            return AuthMode::ApiKey;
        }
        AuthMode::Chatgpt
    }

    fn storage_mode(
        &self,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
    ) -> AuthCredentialsStoreMode {
        if self.resolved_mode() == AuthMode::ChatgptAuthTokens {
            AuthCredentialsStoreMode::Ephemeral
        } else {
            auth_credentials_store_mode
        }
    }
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
        let CodexAuth::Chatgpt(auth) = auth else {
            return None;
        };
        let snapshot = auth.current_auth_json()?;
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
                &self.auth.as_ref().map(CodexAuth::api_auth_mode),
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
    ExternalRefresh,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnauthorizedRecoveryMode {
    Managed,
    External,
}

// UnauthorizedRecovery is a state machine that handles an attempt to refresh the authentication when requests
// to API fail with 401 status code.
// The client calls next() every time it encounters a 401 error, one time per retry.
// For API key based authentication, we don't do anything and let the error bubble to the user.
//
// For ChatGPT based authentication, we:
// 1. Attempt to reload the auth data from disk. We only reload if the account id matches the one the current process is running as.
// 2. Attempt to refresh the token using OAuth token refresh flow.
// If after both steps the server still responds with 401 we let the error bubble to the user.
//
// For external auth sources, UnauthorizedRecovery retries once by asking the
// configured provider to refresh and caching the returned auth through the same
// path used by other auth sources.
pub struct UnauthorizedRecovery {
    manager: Arc<AuthManager>,
    step: UnauthorizedRecoveryStep,
    expected_account_id: Option<String>,
    mode: UnauthorizedRecoveryMode,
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
    /// External auth (for example a provider auth command) resolves lazily, so a
    /// recovery created before that first resolution binds to the identity `next()`
    /// first observes instead of treating the initial resolution as an account change.
    const UNRESOLVED_EXTERNAL_EPOCH: u64 = u64::MAX;

    fn new(manager: Arc<AuthManager>) -> Self {
        let (expected_epoch, cached_auth) =
            manager.policy_auth_snapshot().unwrap_or((u64::MAX, None));
        let expected_account_id = cached_auth.as_ref().and_then(CodexAuth::get_account_id);
        let mode = if manager.has_external_auth() {
            UnauthorizedRecoveryMode::External
        } else {
            UnauthorizedRecoveryMode::Managed
        };
        let unresolved_external =
            mode == UnauthorizedRecoveryMode::External && cached_auth.is_none();
        let expected_epoch = if unresolved_external {
            Self::UNRESOLVED_EXTERNAL_EPOCH
        } else {
            expected_epoch
        };
        let step = match mode {
            UnauthorizedRecoveryMode::Managed => UnauthorizedRecoveryStep::Reload,
            UnauthorizedRecoveryMode::External => UnauthorizedRecoveryStep::ExternalRefresh,
        };
        Self {
            manager,
            step,
            expected_account_id,
            expected_epoch,
            mode,
            replacement_retried: false,
        }
    }

    pub fn has_next(&self) -> bool {
        if self.manager.has_external_api_key_auth() {
            return !matches!(self.step, UnauthorizedRecoveryStep::Done);
        }

        if !self
            .manager
            .auth_cached()
            .as_ref()
            .is_some_and(CodexAuth::supports_unauthorized_recovery)
        {
            return false;
        }

        if self.mode == UnauthorizedRecoveryMode::External && !self.manager.has_external_auth() {
            return false;
        }

        !matches!(self.step, UnauthorizedRecoveryStep::Done)
    }

    pub fn unavailable_reason(&self) -> &'static str {
        if self.manager.has_external_api_key_auth() {
            return if matches!(self.step, UnauthorizedRecoveryStep::Done) {
                "recovery_exhausted"
            } else {
                "ready"
            };
        }

        if self
            .manager
            .auth_cached()
            .as_ref()
            .is_some_and(CodexAuth::is_personal_access_token_auth)
        {
            return "not_refreshable_auth";
        }

        if !self
            .manager
            .auth_cached()
            .as_ref()
            .is_some_and(CodexAuth::supports_unauthorized_recovery)
        {
            return "not_chatgpt_auth";
        }

        if self.mode == UnauthorizedRecoveryMode::External && !self.manager.has_external_auth() {
            return "no_external_auth";
        }

        if matches!(self.step, UnauthorizedRecoveryStep::Done) {
            return "recovery_exhausted";
        }

        "ready"
    }

    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            UnauthorizedRecoveryMode::Managed => "managed",
            UnauthorizedRecoveryMode::External => "external",
        }
    }

    pub fn step_name(&self) -> &'static str {
        match self.step {
            UnauthorizedRecoveryStep::Reload => "reload",
            UnauthorizedRecoveryStep::RefreshToken => "refresh_token",
            UnauthorizedRecoveryStep::ExternalRefresh => "external_refresh",
            UnauthorizedRecoveryStep::Done => "done",
        }
    }

    pub async fn next(&mut self) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        let revision = *self.manager.state.auth_change_tx.borrow();
        self.next_with_rejected_revision(Some(revision), None).await
    }

    /// Recover credentials from a request that used this immutable auth snapshot.
    pub async fn next_with_auth(
        &mut self,
        rejected_auth: &CodexAuth,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        let revision = self.manager.auth_revision_for_snapshot(rejected_auth);
        self.next_with_rejected_revision(revision, Some(rejected_auth)).await
    }

    /// The revision must come from the request's actual credential projection,
    /// not from recovery construction or the time its 401 response arrives.
    pub async fn next_with_auth_revision(
        &mut self,
        rejected_revision: u64,
        rejected_auth: Option<&CodexAuth>,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        self.next_with_rejected_revision(Some(rejected_revision), rejected_auth).await
    }

    async fn next_with_rejected_revision(
        &mut self,
        rejected_revision: Option<u64>,
        rejected_auth: Option<&CodexAuth>,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        if !self.has_next() {
            return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                RefreshTokenFailedReason::Other,
                "No more recovery steps available.",
            )));
        }

        let (current_epoch, current_revision, current_auth) = self.manager.recovery_auth_snapshot()?;
        if self.mode == UnauthorizedRecoveryMode::External
            && self.expected_epoch == Self::UNRESOLVED_EXTERNAL_EPOCH
            && let Some(auth) = current_auth.as_ref()
        {
            if let Some(rejected) = rejected_auth
                && (auth.api_auth_mode() != rejected.api_auth_mode()
                    || auth.get_account_id() != rejected.get_account_id()
                    || auth.get_chatgpt_user_id() != rejected.get_chatgpt_user_id()
                    || auth.account_plan_type() != rejected.account_plan_type()
                    || auth.uses_codex_backend() != rejected.uses_codex_backend()
                    || auth.lifecycle_id() != rejected.lifecycle_id())
            {
                self.step = UnauthorizedRecoveryStep::Done;
                return Err(permanent_external_auth_error(
                    REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
                ));
            }
            self.expected_epoch = current_epoch;
            self.expected_account_id = auth.get_account_id();
        }
        if current_epoch != self.expected_epoch
            || current_auth.as_ref().and_then(CodexAuth::get_account_id)
                != self.expected_account_id
        {
            self.step = UnauthorizedRecoveryStep::Done;
            return Err(permanent_external_auth_error(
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
                            return Err(permanent_external_auth_error(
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
            UnauthorizedRecoveryStep::RefreshToken | UnauthorizedRecoveryStep::ExternalRefresh => {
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
            UnauthorizedRecoveryStep::ExternalRefresh => UnauthorizedRecoveryStep::ExternalRefresh,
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
    auth: ChatgptAuth,
    expected: AuthDotJson,
    response: RefreshResponse,
}

struct AuthManagerState {
    codex_home: PathBuf,
    inner: RwLock<CachedAuth>,
    auth_change_tx: watch::Sender<u64>,
    enable_codex_api_key_env: bool,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    forced_login_restrictions: RwLock<(Option<ForcedLoginMethod>, Option<Vec<String>>)>,
    managed_auth_policy: ManagedAuthPolicy,
    chatgpt_base_url: Option<String>,
    agent_identity_authapi_base_url: Option<String>,
    refresh_lock: Arc<Semaphore>,
    managed_refresh_outcome: Mutex<Option<ManagedRefreshOutcome>>,
    pending_rotation: Mutex<Option<Arc<PendingRotation>>>,
    agent_identity_lock: Arc<Semaphore>,
    agent_identity_bootstrap_cooldown: Mutex<AgentIdentityBootstrapCooldown>,
    external_auth: RwLock<ExternalAuthState>,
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

    /// Returns the CLI auth credential storage mode for auth loading.
    fn cli_auth_credentials_store_mode(&self) -> AuthCredentialsStoreMode;

    /// Returns the backend to use when CLI auth keyring storage is selected.
    fn auth_keyring_backend_kind(&self) -> AuthKeyringBackendKind;

    /// Returns the resolved login-method restriction, if any.
    fn forced_login_method(&self) -> Option<ForcedLoginMethod>;

    /// Returns the workspace IDs that ChatGPT auth should be restricted to, if any.
    fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>>;

    /// Returns administrator-managed authentication restrictions.
    fn managed_auth_policy(&self) -> ManagedAuthPolicy;

    /// Returns the ChatGPT backend base URL used for first-party backend authorization.
    fn chatgpt_base_url(&self) -> String;

    /// Returns route-selection settings for auth-owned clients.
    fn auth_route_config(&self) -> AuthRouteConfig;
}

impl Debug for AuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthManager")
            .field("codex_home", &self.state.codex_home)
            .field("inner", &self.state.inner)
            .field("enable_codex_api_key_env", &self.state.enable_codex_api_key_env)
            .field(
                "auth_credentials_store_mode",
                &self.state.auth_credentials_store_mode,
            )
            .field("keyring_backend_kind", &self.state.keyring_backend_kind)
            .field("forced_login_restrictions", &self.state.forced_login_restrictions)
            .field("managed_auth_policy", &self.state.managed_auth_policy)
            .field("chatgpt_base_url", &self.state.chatgpt_base_url)
            .field("auth_route_config", &self.state.auth_route_config)
            .field("has_external_auth", &self.has_external_auth())
            .finish_non_exhaustive()
    }
}

fn default_agent_identity_authapi_base_url() -> Option<String> {
    agent_identity_authapi_base_url(/*chatgpt_base_url*/ None).ok()
}

impl AuthManager {
    /// Create a new manager loading the initial auth using the provided
    /// preferred auth method. Errors loading auth are swallowed; `auth()` will
    /// simply return `None` in that case so callers can treat it as an
    /// unauthenticated state.
    pub async fn new(
        codex_home: PathBuf,
        enable_codex_api_key_env: bool,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        chatgpt_base_url: Option<String>,
        keyring_backend_kind: AuthKeyringBackendKind,
        auth_route_config: AuthRouteConfig,
    ) -> Self {
        Self::new_from_auth_config(
            AuthConfig {
                codex_home,
                auth_credentials_store_mode,
                keyring_backend_kind,
                forced_login_method: None,
                chatgpt_base_url,
                forced_chatgpt_workspace_id,
                managed_auth_policy: ManagedAuthPolicy::default(),
                auth_route_config,
            },
            enable_codex_api_key_env,
        )
        .await
    }

    async fn new_from_auth_config(auth_config: AuthConfig, enable_codex_api_key_env: bool) -> Self {
        let (managed_auth, load_error) = match auth_config.load_auth(enable_codex_api_key_env).await {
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
            auth_credentials_store_mode,
            keyring_backend_kind,
            forced_login_method,
            chatgpt_base_url,
            forced_chatgpt_workspace_id,
            managed_auth_policy,
            auth_route_config,
        } = auth_config;
        let agent_identity_authapi_base_url =
            agent_identity_authapi_base_url(chatgpt_base_url.as_deref()).ok();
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
                enable_codex_api_key_env,
                auth_credentials_store_mode,
                keyring_backend_kind,
                forced_login_restrictions: RwLock::new((
                    forced_login_method,
                    forced_chatgpt_workspace_id,
                )),
                managed_auth_policy,
                chatgpt_base_url,
                agent_identity_authapi_base_url,
                refresh_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
                managed_refresh_outcome: Mutex::new(None),
                pending_rotation: Mutex::new(None),
                agent_identity_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
                agent_identity_bootstrap_cooldown: Mutex::default(),
                external_auth: RwLock::new(ExternalAuthState::default()),
                auth_route_config,
            }),
        }
    }




    pub fn external_bearer_only(config: ModelProviderAuthInfo) -> Arc<Self> {
        let (auth_change_tx, _auth_change_rx) = watch::channel(0);
        Arc::new(Self {
            state: Arc::new(AuthManagerState {
                codex_home: PathBuf::from("non-existent"),
                inner: RwLock::new(CachedAuth {
                    auth: None,
                    load_error: None,
                    load_publications: 0,
                    last_load_retirement: 0,
                    retired_managed_lifecycles: Vec::new(),
                    policy_epoch: 0,
                    identity_epoch: 0,
                    permanent_refresh_failure: None,
                }),
                auth_change_tx,
                enable_codex_api_key_env: false,
                auth_credentials_store_mode: AuthCredentialsStoreMode::File,
                keyring_backend_kind: AuthKeyringBackendKind::default(),
                forced_login_restrictions: RwLock::new((None, None)),
                managed_auth_policy: ManagedAuthPolicy::default(),
                chatgpt_base_url: None,
                agent_identity_authapi_base_url: default_agent_identity_authapi_base_url(),
                refresh_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
                managed_refresh_outcome: Mutex::new(None),
                pending_rotation: Mutex::new(None),
                agent_identity_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
                agent_identity_bootstrap_cooldown: Mutex::default(),
                external_auth: RwLock::new(ExternalAuthState {
                    source: Some(ExternalAuthSource::Runtime(Arc::new(BearerTokenRefresher::new(config)))),
                    generation: Arc::new(()),
                    mirror: None,
                }),
                // External bearer auth refreshes by running the provider's command and never makes
                // auth-owned HTTP requests, so this route is intentionally inert.
                auth_route_config: AuthRouteConfig::from_http_client_factory(HttpClientFactory::new(
                    OutboundProxyPolicy::ReqwestDefault,
                )),
            }),
        })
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
        if self.has_external_auth() {
            self.reload().await;
            let cached = self.state.inner.read().ok()?;
            return if (initial_auth.is_some() && cached.policy_epoch != expected_epoch)
                || Self::check_cached_auth_load(&cached).is_err()
            {
                None
            } else {
                cached.auth.clone()
            };
        }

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

    pub async fn agent_identity_auth(
        &self,
        policy: AgentIdentityAuthPolicy,
        session_source: SessionSource,
    ) -> std::io::Result<Option<AgentIdentityAuth>> {
        let Some(auth) = self.auth().await else {
            return Ok(None);
        };
        if policy == AgentIdentityAuthPolicy::ChatGptAuth && matches!(auth, CodexAuth::Chatgpt(_)) {
            let bootstrap_permit = Arc::new(
                Arc::clone(&self.state.agent_identity_lock)
                    .acquire_owned()
                    .await
                    .map_err(std::io::Error::other)?,
            );
            let effective_chatgpt_workspaces = self.effective_chatgpt_workspaces();
            let cooldown_key = ManagedChatGptAgentIdentityBinding::from_auth(
                &auth,
                effective_chatgpt_workspaces.clone(),
            )
            .and_then(|binding| {
                self.state.agent_identity_authapi_base_url
                    .as_ref()
                    .map(|base_url| (binding.account_id, base_url.clone()))
            });
            let cooldown_error = cooldown_key.as_ref().and_then(|(account_id, authapi_base_url)| {
                self.state.agent_identity_bootstrap_cooldown.lock().ok().and_then(|mut cooldown| {
                    cooldown.error_for(account_id, authapi_base_url, Instant::now())
                })
            });
            if let Some(error) = cooldown_error {
                tracing::warn!("agent identity bootstrap retry suppressed during shared cooldown");
                return Err(std::io::Error::other(error));
            }

            let result = auth
                .agent_identity_auth(
                    policy,
                    self.state.agent_identity_authapi_base_url.as_deref(),
                    effective_chatgpt_workspaces,
                    &self.state.auth_route_config,
                    session_source,
                    Some(&bootstrap_permit),
                )
                .await;
            if let Ok(mut cooldown) = self.state.agent_identity_bootstrap_cooldown.lock() {
                if let (Err(err), Some((account_id, authapi_base_url))) = (&result, cooldown_key)
                    && let Some(error) = AgentIdentityAuthError::bootstrap_unavailable(err).cloned()
                {
                    cooldown.record_failure(account_id, authapi_base_url, error, Instant::now());
                } else {
                    cooldown.clear();
                }
            }
            return result;
        }
        auth.agent_identity_auth(
            policy,
            self.state.agent_identity_authapi_base_url.as_deref(),
            self.effective_chatgpt_workspaces(),
            &self.state.auth_route_config,
            session_source,
            None,
        )
        .await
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
        let (generation, source) = self.external_auth_snapshot()
            .ok_or_else(|| std::io::Error::other("external auth lock is poisoned"))?;
        let started = self.start_load_publication(&generation, keep_anchor)?;
        let new_auth = self.load_auth(source.as_ref()).await;
        self.with_current_external_auth(&generation, || match new_auth {
            Ok(auth) => {
                let mode = auth.as_ref().map(CodexAuth::api_auth_mode);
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
        })?
    }

    /// Retries a failed credential load from `auth()`. Same publication rules
    /// as `reload()`; logged separately so the retry path is attributable.
    async fn retry_failed_auth_load(&self) {
        tracing::info!("Retrying failed auth load");
        let Some((generation, source)) = self.external_auth_snapshot() else {
            return;
        };
        let Ok(started) = self.load_publication_revision() else {
            return;
        };
        let new_auth = self.load_auth(source.as_ref()).await;
        let _ = self.with_current_external_auth(&generation, || match new_auth {
            Ok(auth) => {
                if let Ok((changed, _)) = self.publish_loaded_auth(auth, started) {
                    tracing::info!("Reloaded auth after failed load, changed: {changed}");
                }
            }
            Err(err) => {
                self.record_load_failure(&err, started, /*keep_anchor*/ true);
            }
        });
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
        if let Some(auth) = cached.auth.as_ref() {
            auth.check_command_bearer_acquisition()?;
        }
        Ok(())
    }

    fn load_publication_revision(&self) -> std::io::Result<u64> {
        self.state.inner
            .read()
            .map(|cached| cached.load_publications)
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))
    }

    fn start_load_publication(&self, generation: &Arc<()>, keep_anchor: bool) -> std::io::Result<u64> {
        if keep_anchor {
            return self.load_publication_revision();
        }
        // The explicit transition already replaced or retired the store's old
        // identity. Fence reloads that read that predecessor before this point.
        self.with_current_external_auth(generation, || {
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
        })?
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
        if let Some(auth) = auth.as_ref() {
            auth.check_command_bearer_acquisition()?;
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
    /// publishes a logout. Store contention and temporary failures from an
    /// installed runtime provider leave the identity anchored and do not count
    /// towards that run. A policy denial takes precedence over an overlapping success,
    /// but even a denial cannot cross an identity retirement fence.
    /// Returns whether cached auth changed.
    fn record_load_failure(&self, err: &std::io::Error, started: u64, keep_anchor: bool) -> bool {
        let policy_denied = is_auth_policy_denial(err);
        let busy = err.kind() == std::io::ErrorKind::WouldBlock;
        let runtime_unavailable = err.get_ref().is_some_and(|inner| inner.is::<RuntimeAuthUnavailable>());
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
        let since = if busy || runtime_unavailable {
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
                || runtime_unavailable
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

        let Some((generation, source)) = self.external_auth_snapshot() else {
            return Ok(ReloadOutcome::Skipped);
        };
        let started = self.load_publication_revision()?;
        let new_auth = match self.load_auth(source.as_ref()).await {
            Ok(auth) => auth,
            Err(err) => {
                self.with_current_external_auth(&generation, || {
                    // Preserve the recovery identity and its revision for a
                    // transient failure, but keep dispatch fail-closed until a
                    // successful credential load. A policy denial or a
                    // persistent failure publishes a logout.
                    self.record_load_failure(&err, started, /*keep_anchor*/ true);
                })?;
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
        self.with_current_external_auth(&generation, || {
            let (_, refresh_changed) = self.publish_loaded_auth(new_auth, started)?;
            Ok(if refresh_changed {
                ReloadOutcome::ReloadedChanged
            } else {
                ReloadOutcome::ReloadedNoChange
            })
        })?
    }

    fn auths_equal_for_refresh(a: Option<&CodexAuth>, b: Option<&CodexAuth>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => match (a.api_auth_mode(), b.api_auth_mode()) {
                (AuthMode::ApiKey, AuthMode::ApiKey) => match (a, b) {
                    (CodexAuth::ApiKey(a), CodexAuth::ApiKey(b)) => {
                        a.api_key == b.api_key
                            && match (&a.command_authority, &b.command_authority) {
                                (None, None) => true,
                                (Some((a, _)), Some((b, _))) => Arc::ptr_eq(a, b),
                                _ => false,
                            }
                    }
                    _ => false,
                },
                (AuthMode::Chatgpt, AuthMode::Chatgpt) => {
                    let a_auth = a.auth_json_snapshot();
                    let b_auth = b.auth_json_snapshot();
                    match (
                        a_auth.as_deref().and_then(|doc| doc.tokens.as_ref()),
                        b_auth.as_deref().and_then(|doc| doc.tokens.as_ref()),
                    ) {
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
                (AuthMode::ChatgptAuthTokens, AuthMode::ChatgptAuthTokens) => {
                    let a_auth = a.auth_json_snapshot();
                    let b_auth = b.auth_json_snapshot();
                    a_auth.as_deref().and_then(|doc| doc.tokens.as_ref())
                        == b_auth.as_deref().and_then(|doc| doc.tokens.as_ref())
                }
                (AuthMode::Headers, AuthMode::Headers) => a == b,
                (AuthMode::AgentIdentity, AuthMode::AgentIdentity) => match (a, b) {
                    (CodexAuth::AgentIdentity(a), CodexAuth::AgentIdentity(b)) => {
                        a.record() == b.record()
                    }
                    _ => false,
                },
                (AuthMode::PersonalAccessToken, AuthMode::PersonalAccessToken) => a == b,
                (AuthMode::BedrockApiKey, AuthMode::BedrockApiKey) => a == b,
                _ => false,
            },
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

    async fn load_auth(
        &self,
        source: Option<&ExternalAuthSource>,
    ) -> std::io::Result<Option<CodexAuth>> {
        if let Some(source) = source {
            let cached_auth = self.auth_cached();
            if !source.is_runtime()
                && cached_auth
                    .as_ref()
                    .is_some_and(|auth| self.refresh_failure_for_auth(auth).is_some())
            {
                return Ok(cached_auth);
            }
            return match self.resolve_external_auth(source).await {
                Ok(auth) => Ok(Some(auth)),
                Err(err) => {
                    tracing::error!("Failed to resolve external auth: {err}");
                    if source.is_runtime() {
                        return Err(err.into());
                    }
                    if let (Some(auth), RefreshTokenError::Permanent(error)) =
                        (cached_auth.as_ref(), &err)
                    {
                        self.record_permanent_refresh_failure_if_unchanged(auth, None, false, error);
                    }
                    Ok(cached_auth)
                }
            };
        }

        let allowed_login_methods = self.allowed_login_methods();
        let effective_chatgpt_workspaces = self.effective_chatgpt_workspaces();
        load_auth(
            &self.state.codex_home,
            self.state.enable_codex_api_key_env,
            self.state.auth_credentials_store_mode,
            Some(&allowed_login_methods),
            effective_chatgpt_workspaces.as_deref(),
            self.state.chatgpt_base_url.as_deref(),
            self.state.keyring_backend_kind,
            self.state.agent_identity_authapi_base_url.as_deref(),
            &self.state.auth_route_config,
        )
        .await
        .map(|auth| {
            auth.filter(|auth| {
                validate_auth_restrictions(
                    Some(&allowed_login_methods),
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
                (Some(CodexAuth::Chatgpt(a)), Some(CodexAuth::Chatgpt(b))) => {
                    a.state.snapshot() != b.state.snapshot()
                }
                _ => false,
            };
        let policy_scope = |auth: &CodexAuth| {
            (
                auth.api_auth_mode(),
                auth.get_chatgpt_user_id(),
                auth.get_account_id(),
                auth.account_plan_type(),
                auth.uses_codex_backend(),
                auth.lifecycle_id(),
            )
        };
        let previous_scope = previous.map(policy_scope);
        let next_scope = new_auth.as_ref().map(policy_scope);
        // Headers expose no verified account/lifecycle identity. Any changed
        // header projection is a new authority, not a proven token rotation.
        let headers_changed = auth_changed_for_refresh
            && (matches!(previous, Some(CodexAuth::Headers(_)))
                || matches!(new_auth.as_ref(), Some(CodexAuth::Headers(_))));
        // Static credentials have no separate local login id. An opaque
        // command bearer can rotate under its explicitly selected command;
        // provider request/catalog scopes still bind to the actual token.
        let same_command_authority = match (previous, new_auth.as_ref()) {
            (Some(CodexAuth::ApiKey(a)), Some(CodexAuth::ApiKey(b))) => {
                match (&a.command_authority, &b.command_authority) {
                    (Some((a, _)), Some((b, _))) => Arc::ptr_eq(a, b),
                    _ => false,
                }
            }
            _ => false,
        };
        let unscoped_credential_changed = auth_changed_for_refresh && !same_command_authority && matches!(
            new_auth.as_ref(),
            Some(CodexAuth::ApiKey(_) | CodexAuth::PersonalAccessToken(_) | CodexAuth::BedrockApiKey(_))
        );
        let policy_changed =
            previous_scope != next_scope || headers_changed || unscoped_credential_changed;
        // A missing account id that becomes known within the same stored login lifecycle
        // completes the current identity. Any other scope change starts a new identity.
        let completes_identity = match (previous_scope, next_scope) {
            (
                Some((mode, user_id, None, plan, codex_backend, Some(lifecycle))),
                Some((
                    next_mode,
                    next_user_id,
                    Some(_),
                    next_plan,
                    next_codex_backend,
                    Some(next_lifecycle),
                )),
            ) => {
                mode == next_mode
                    && user_id == next_user_id
                    && plan == next_plan
                    && codex_backend == next_codex_backend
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

    pub async fn set_external_auth(
        &self,
        external_auth: Arc<dyn ExternalAuth>,
    ) -> Result<(), RefreshTokenError> {
        if self.has_configured_external_auth() {
            return Err(permanent_external_auth_error(
                "configuration-backed external auth cannot be replaced at runtime",
            ));
        }
        let external_auth_source = ExternalAuthSource::Runtime(external_auth);
        let auth = self.resolve_external_auth(&external_auth_source).await?;
        let mirror_key = self.prepare_external_auth_mirror_key(&external_auth_source, &auth).await?;
        let mirror = Self::prepare_external_auth_mirror(mirror_key, &auth)?;
        let changed = with_ephemeral_auth_store(|store| {
            let mut source = self.state.external_auth.write()
                .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
            if matches!(source.source.as_ref(), Some(ExternalAuthSource::Configured(_))) {
                return Ok(None);
            }
            // Recheck live restrictions before changing any publication owner.
            if let Err(error) = self.validate_external_auth(&auth, &external_auth_source) {
                return Ok(Some(Err(error)));
            }
            let mut cached = self.state.inner.write()
                .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
            auth.check_command_bearer_acquisition()?;
            Self::replace_external_auth_mirror(&mut source, store, mirror);
            source.source = Some(external_auth_source);
            source.generation = Arc::new(());
            Self::advance_load_retirement(&mut cached);
            Ok(Some(Ok(self.publish_auth_locked(&mut cached, Some(auth)).0)))
        })
        .map_err(RefreshTokenError::Transient)?
        .ok_or_else(|| permanent_external_auth_error(
            "configuration-backed external auth cannot be replaced at runtime",
        ))??;
        Self::trace_auth_publication(changed);
        Ok(())
    }

    /// Installs an external auth source selected from process configuration at startup.
    ///
    /// Unlike [`Self::set_external_auth`], configured auth is host-owned: runtime account APIs
    /// cannot replace or clear it, and its credentials are not copied into the process-wide auth
    /// store. Call this once while constructing the manager, before exposing it to clients.
    pub async fn set_configured_external_auth(
        &self,
        external_auth: Arc<dyn ExternalAuth>,
    ) -> Result<(), RefreshTokenError> {
        if self.has_external_auth() {
            return Err(permanent_external_auth_error(
                "external auth is already configured",
            ));
        }
        let external_auth_source = ExternalAuthSource::Configured(external_auth);
        let auth = self.resolve_external_auth(&external_auth_source).await?;
        let mut source = self.state
            .external_auth
            .write()
            .map_err(|_| permanent_external_auth_error("external auth lock is poisoned"))?;
        if source.source.is_some() {
            return Err(permanent_external_auth_error(
                "external auth is already configured",
            ));
        }
        self.validate_external_auth(&auth, &external_auth_source)?;
        source.source = Some(external_auth_source.clone());
        source.generation = Arc::new(());
        let generation = Arc::clone(&source.generation);
        drop(source);
        self.commit_external_auth(auth, None, &generation, None)
    }

    /// Clears only auth installed through the runtime API. Configured auth is immutable.
    pub fn clear_external_auth(&self) {
        if let Err(error) = with_ephemeral_auth_store(|store| {
            let mut source = self.state.external_auth.write()
                .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
            if matches!(source.source.as_ref(), Some(ExternalAuthSource::Runtime(_))) {
                Self::replace_external_auth_mirror(&mut source, store, None);
                source.source.take();
                source.generation = Arc::new(());
                self.set_cached_auth(/*new_auth*/ None);
            }
            Ok(())
        }) {
            tracing::error!(%error, "failed to clear runtime external auth");
        }
    }

    pub fn set_forced_chatgpt_workspace_id(&self, workspace_id: Option<Vec<String>>) {
        if let Err(error) = self.update_login_restrictions(|method| (method, workspace_id)) {
            tracing::error!(%error, "failed to update forced login workspace");
        }
    }

    /// Credential-store ownership is process-scoped; do not report a successful
    /// write to a new store while this manager still reads and retires the old one.
    pub fn check_credential_store_config(
        &self,
        config: &impl AuthManagerConfig,
    ) -> std::io::Result<()> {
        if self.state.codex_home != config.codex_home()
            || self.state.auth_credentials_store_mode != config.cli_auth_credentials_store_mode()
            || self.state.keyring_backend_kind != config.auth_keyring_backend_kind()
        {
            return Err(std::io::Error::other(
                "credential-store configuration changed; restart the app server before account operations",
            ));
        }
        Ok(())
    }

    /// Rebind user-configured restrictions without weakening managed requirements.
    /// Source -> restrictions -> cache is the publication order; no IO or await
    /// occurs under these locks. Retire in-flight loads before clearing the cache.
    pub fn set_login_restrictions(
        &self,
        method: Option<ForcedLoginMethod>,
        workspaces: Option<Vec<String>>,
    ) -> std::io::Result<bool> {
        self.update_login_restrictions(|_| (method, workspaces))
    }

    fn update_login_restrictions(
        &self,
        update: impl FnOnce(Option<ForcedLoginMethod>) -> (Option<ForcedLoginMethod>, Option<Vec<String>>),
    ) -> std::io::Result<bool> {
        let mut source = self.state.external_auth.write()
            .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
        let mut restrictions = self.state.forced_login_restrictions.write()
            .map_err(|_| std::io::Error::other("login restrictions lock is poisoned"))?;
        let (method, workspaces) = update(restrictions.0);
        if restrictions.0 == method && restrictions.1 == workspaces {
            return Ok(false);
        }
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        *restrictions = (method, workspaces);
        source.generation = Arc::new(());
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
        self.state.forced_login_restrictions
            .read()
            .ok()
            .and_then(|guard| guard.1.clone())
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        self.state.managed_auth_policy
            .effective_chatgpt_workspaces(self.forced_chatgpt_workspace_id().as_deref())
    }

    pub fn is_login_method_allowed(&self, method: ForcedLoginMethod) -> bool {
        let restrictions = self.state.forced_login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.managed_auth_policy.allows_login_method(
            method,
            restrictions.0,
            restrictions.1.as_deref(),
        )
    }

    fn allowed_login_methods(&self) -> Vec<ForcedLoginMethod> {
        let restrictions = self.state.forced_login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.managed_auth_policy.allowed_login_methods(
            restrictions.0,
            restrictions.1.as_deref(),
        )
    }

    pub fn has_external_auth(&self) -> bool {
        self.external_auth_source().is_some()
    }

    pub fn has_configured_external_auth(&self) -> bool {
        self.state.external_auth.read().ok().is_some_and(|source| {
            matches!(source.source.as_ref(), Some(ExternalAuthSource::Configured(_)))
        })
    }

    pub fn is_external_chatgpt_auth_active(&self) -> bool {
        self.auth_cached()
            .as_ref()
            .is_some_and(CodexAuth::is_external_chatgpt_tokens)
    }

    pub fn codex_api_key_env_enabled(&self) -> bool {
        self.state.enable_codex_api_key_env
    }

    /// Convenience constructor returning an `Arc` wrapper.
    pub async fn shared(
        codex_home: PathBuf,
        enable_codex_api_key_env: bool,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
        chatgpt_base_url: Option<String>,
        keyring_backend_kind: AuthKeyringBackendKind,
        auth_route_config: AuthRouteConfig,
    ) -> Arc<Self> {
        Arc::new(
            Self::new(
                codex_home,
                enable_codex_api_key_env,
                auth_credentials_store_mode,
                forced_chatgpt_workspace_id,
                chatgpt_base_url,
                keyring_backend_kind,
                auth_route_config,
            )
            .await,
        )
    }

    /// Convenience constructor returning an `Arc` wrapper from resolved config.
    pub async fn shared_from_config(
        config: &impl AuthManagerConfig,
        enable_codex_api_key_env: bool,
    ) -> Arc<Self> {
        Self::shared_from_auth_config(
            AuthConfig::from_config(config),
            enable_codex_api_key_env,
        )
        .await
    }

    /// Builds a shared manager using restrictions resolved before authentication.
    pub async fn shared_from_auth_config(
        auth_config: AuthConfig,
        enable_codex_api_key_env: bool,
    ) -> Arc<Self> {
        Arc::new(Self::new_from_auth_config(auth_config, enable_codex_api_key_env).await)
    }

    pub fn unauthorized_recovery(self: &Arc<Self>) -> UnauthorizedRecovery {
        UnauthorizedRecovery::new(Arc::clone(self))
    }

    fn external_auth_source(&self) -> Option<ExternalAuthSource> {
        self.external_auth_snapshot().and_then(|(_, source)| source)
    }

    fn external_auth_snapshot(&self) -> Option<(Arc<()>, Option<ExternalAuthSource>)> {
        self.state.external_auth
            .read()
            .ok()
            .map(|state| (Arc::clone(&state.generation), state.source.clone()))
    }

    /// The callback must touch memory only: never wait on a provider or storage under this lock.
    fn with_current_external_auth<T>(
        &self,
        generation: &Arc<()>,
        action: impl FnOnce() -> T,
    ) -> std::io::Result<T> {
        let state = self.state.external_auth.read()
            .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
        if !Arc::ptr_eq(&state.generation, generation) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "external auth source changed while credentials were loading",
            ));
        }
        Ok(action())
    }

    fn has_external_api_key_auth(&self) -> bool {
        self.has_external_auth()
            && self
                .auth_cached()
                .as_ref()
                .is_some_and(CodexAuth::is_api_key_auth)
    }

    async fn resolve_external_auth(
        &self,
        source: &ExternalAuthSource,
    ) -> Result<CodexAuth, RefreshTokenError> {
        let external_auth = source.provider();
        let auth = external_auth.resolve().await.map_err(|error| {
            if source.is_runtime() {
                let kind = error.kind();
                RefreshTokenError::Transient(std::io::Error::new(kind, RuntimeAuthUnavailable(error)))
            } else {
                source.classify_provider_error(error)
            }
        })?;
        self.validate_external_auth(&auth, source)?;
        Ok(auth)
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
        if auth_before_reload
            .as_ref()
            .is_some_and(|auth| auth.is_api_key_auth() || auth.is_personal_access_token_auth())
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
            return Err(permanent_external_auth_error(
                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
            ));
        }
        if rejected_revision.is_none_or(|revision| current_revision != revision) {
            // A preceding recovery replaced the rejected credentials while we
            // waited. Retry those credentials instead of rotating them again.
            // Identity/eligibility checks above must still run on this path.
            return Ok(false);
        }
        let managed = matches!(&auth, Some(CodexAuth::Chatgpt(_))) && !self.has_external_auth();
        self.refresh_token_from_snapshot(auth, &refresh_permit, started)
            .await?;
        if managed {
            let (next_epoch, next_revision, _) = self.recovery_auth_snapshot()?;
            if next_epoch != epoch {
                return Err(permanent_external_auth_error(REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE));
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
            if recheck_managed_successor
                && let CodexAuth::Chatgpt(managed) = &auth
                && let Some(expected) = managed.current_auth_json()
                && self.adopt_managed_refresh_replacement(managed, &expected).await?
            {
                return Ok(());
            }
            return Err(RefreshTokenError::Permanent(error));
        }

        if self.has_external_auth() {
            let result = self.refresh_external_auth(ExternalAuthRefreshReason::Unauthorized).await;
            if let Err(RefreshTokenError::Permanent(error)) = &result {
                self.record_permanent_refresh_failure_if_unchanged(&auth, None, false, error);
            }
            return result;
        }
        match &auth {
            CodexAuth::Chatgpt(chatgpt_auth) => {
                self.refresh_and_persist_chatgpt_token(&auth, chatgpt_auth, refresh_permit, started)
                    .await
            }
            CodexAuth::ApiKey(_)
            | CodexAuth::ChatgptAuthTokens(_)
            | CodexAuth::Headers(_)
            | CodexAuth::AgentIdentity(_)
            | CodexAuth::PersonalAccessToken(_)
            | CodexAuth::BedrockApiKey(_) => Ok(()),
        }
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
        self.ensure_logout_allowed()?;
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                // Do not hold auth or process-local storage locks during filesystem/keyring operations.
                // A managed-store failure leaves the active provider and cache unchanged.
                let removed_managed = logout(
                    &manager.state.codex_home,
                    manager.state.auth_credentials_store_mode,
                    manager.state.keyring_backend_kind,
                )?;
                let removed_ephemeral_store =
                    if manager.state.auth_credentials_store_mode == AuthCredentialsStoreMode::Ephemeral {
                        false
                    } else {
                        logout(
                            &manager.state.codex_home,
                            AuthCredentialsStoreMode::Ephemeral,
                            manager.state.keyring_backend_kind,
                        )?
                    };
                let removed_ephemeral = with_ephemeral_auth_entry(&manager.state.codex_home, |entry| {
                    let mut state = manager.state
                        .external_auth
                        .write()
                        .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
                    if matches!(
                        state.source.as_ref(),
                        Some(ExternalAuthSource::Configured(_))
                    ) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "configuration-backed external auth cannot be logged out",
                        ));
                    }
                    state.source = None;
                    state.generation = Arc::new(());
                    manager.set_cached_auth(None);
                    Ok(match entry {
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            entry.remove();
                            true
                        }
                        std::collections::hash_map::Entry::Vacant(_) => false,
                    })
                })?;
                Ok::<_, std::io::Error>(removed_managed || removed_ephemeral_store || removed_ephemeral)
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
        self.ensure_logout_allowed()?;
        let snapshot = PreparedAuthLogout::capture_async(
            &self.state.codex_home,
            self.state.auth_credentials_store_mode,
            self.state.keyring_backend_kind,
        )
        .await?;
        let (generation, source) = self
            .external_auth_snapshot()
            .ok_or_else(|| std::io::Error::other("external auth lock is poisoned"))?;
        let retiring_lifecycle = snapshot.managed_lifecycle();
        if source.is_none()
            && let Err(err) = revoke_auth_tokens(snapshot.managed_auth(), &self.state.auth_route_config).await
        {
            tracing::warn!("failed to revoke auth tokens during logout: {err}");
        }
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                let (removed, _) = match snapshot.retire() {
                    Ok(result) => result,
                    Err(err) => {
                        if source.is_none()
                            && snapshot.managed_auth().is_some_and(|auth| auth.resolved_mode() == AuthMode::Chatgpt)
                        {
                            // The backend may have advanced its revision before reporting a failed
                            // delete. Neither incarnation of the retiring login may publish again.
                            manager.fence_failed_retirement([retiring_lifecycle, snapshot.managed_lifecycle()]);
                        }
                        return Err(err);
                    }
                };
                let removed_external = with_ephemeral_auth_entry(&manager.state.codex_home, |entry| {
                    let mut state = manager.state
                        .external_auth
                        .write()
                        .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
                    if Arc::ptr_eq(&state.generation, &generation) {
                        let removed = state.source.take().is_some();
                        state.generation = Arc::new(());
                        // Match the existing store -> source -> cache lock order. A
                        // same-source refresh may have mirrored rotated tokens while
                        // revocation waited; remove only that source's current value.
                        let current = manager.auth_cached().and_then(|auth| auth.get_current_auth_json());
                        let mirror = state.mirror.take();
                        let removed_entry = match entry {
                            std::collections::hash_map::Entry::Occupied(entry)
                                if mirror.as_ref().map_or_else(
                                    || Some(entry.get().as_ref()) == current.as_ref(),
                                    |mirror| Arc::ptr_eq(&mirror.record, entry.get()),
                                ) => {
                                    entry.remove();
                                    true
                                }
                            _ => false,
                        };
                        Ok(removed || removed_entry)
                    } else {
                        Ok(false)
                    }
                })?;
                Ok::<_, std::io::Error>(removed || removed_external)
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

    fn ensure_logout_allowed(&self) -> std::io::Result<()> {
        if self.has_configured_external_auth() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "configuration-backed external auth is managed by the host and cannot be logged out",
            ));
        }
        Ok(())
    }

    /// Returns the precise kind of credentials backing the current authentication.
    pub fn get_api_auth_mode(&self) -> Option<AuthMode> {
        self.auth_cached().as_ref().map(CodexAuth::api_auth_mode)
    }

    /// Returns the effective backend auth mode for the current authentication.
    pub fn auth_mode(&self) -> Option<AuthMode> {
        self.auth_cached().as_ref().map(CodexAuth::auth_mode)
    }

    pub fn current_auth_uses_codex_backend(&self) -> bool {
        self.get_api_auth_mode()
            .is_some_and(AuthMode::uses_codex_backend)
    }

    fn should_refresh_proactively(auth: &CodexAuth) -> bool {
        let chatgpt_auth = match auth {
            CodexAuth::Chatgpt(chatgpt_auth) => chatgpt_auth,
            _ => return false,
        };

        let auth_dot_json = chatgpt_auth.state.snapshot();
        if let Some(tokens) = auth_dot_json.tokens.as_ref() {
            match chatgpt_auth.state.access_expiration.get_or_init(|| {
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

    async fn refresh_external_auth(
        &self,
        reason: ExternalAuthRefreshReason,
    ) -> Result<(), RefreshTokenError> {
        let Some((generation, Some(source))) = self.external_auth_snapshot() else {
            return Err(RefreshTokenError::Transient(std::io::Error::other(
                "external auth is not configured",
            )));
        };
        let external_auth = source.provider();
        let (started, previous_account_id) = {
            let cached = self.state.inner.read().map_err(|_| {
                RefreshTokenError::Transient(std::io::Error::other("auth lock is poisoned"))
            })?;
            (cached.load_publications, cached.auth.as_ref().and_then(CodexAuth::get_account_id))
        };
        let context = ExternalAuthRefreshContext {
            reason,
            previous_account_id: previous_account_id.clone(),
        };

        let refreshed = external_auth
            .refresh(context)
            .await
            .map_err(|error| source.classify_provider_error(error))?;
        self.validate_external_auth(&refreshed, &source)?;
        if let Some(expected) = previous_account_id.as_deref()
            && refreshed.get_account_id().as_deref() != Some(expected)
        {
            return Err(permanent_external_auth_error(
                "authentication account changed during external refresh; log in explicitly",
            ));
        }
        let mirror_key = self.prepare_external_auth_mirror_key(&source, &refreshed).await?;
        self.commit_external_auth(refreshed, mirror_key, &generation, Some(started))?;
        Ok(())
    }

    async fn prepare_external_auth_mirror_key(
        &self,
        source: &ExternalAuthSource,
        auth: &CodexAuth,
    ) -> Result<Option<String>, RefreshTokenError> {
        if !source.is_runtime() || !auth.is_external_chatgpt_tokens() {
            return Ok(None);
        }
        let home = self.state.codex_home.clone();
        tokio::task::spawn_blocking(move || ephemeral_auth_entry_key(&home))
            .await
            .map_err(std::io::Error::other)?
            .map(Some)
            .map_err(RefreshTokenError::Transient)
    }

    fn prepare_external_auth_mirror(
        key: Option<String>,
        auth: &CodexAuth,
    ) -> Result<Option<ExternalAuthMirror>, RefreshTokenError> {
        key.map(|key| {
            let record = auth.get_current_auth_json().ok_or_else(|| {
                RefreshTokenError::Transient(std::io::Error::other(
                    "external ChatGPT auth tokens are missing auth state",
                ))
            })?;
            // Providers may return the exact same shared auth snapshot. Give
            // each store publication independent retirement identity.
            Ok(ExternalAuthMirror { key, record: Arc::new(record) })
        })
        .transpose()
    }

    fn replace_external_auth_mirror(
        source: &mut ExternalAuthState,
        store: &mut std::collections::HashMap<String, Arc<AuthDotJson>>,
        mirror: Option<ExternalAuthMirror>,
    ) {
        if let Some(old) = source.mirror.take() {
            old.remove_if_current(store);
        }
        if let Some(mirror) = mirror {
            store.insert(mirror.key.clone(), Arc::clone(&mirror.record));
            source.mirror = Some(mirror);
        }
    }

    fn commit_external_auth(
        &self,
        auth: CodexAuth,
        mirror_key: Option<String>,
        generation: &Arc<()>,
        started: Option<u64>,
    ) -> Result<(), RefreshTokenError> {
        let mirror = Self::prepare_external_auth_mirror(mirror_key, &auth)?;
        let changed = with_ephemeral_auth_store(|store| {
            let mut source = self.state.external_auth.write()
                .map_err(|_| std::io::Error::other("external auth lock is poisoned"))?;
            if !Arc::ptr_eq(&source.generation, generation) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "external auth source changed while credentials were loading",
                ));
            }
            let mut cached = self.state.inner.write()
                .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
            if let Some(started) = started {
                Self::check_load_publication(&cached, started)?;
            }
            auth.check_command_bearer_acquisition()?;
            if started.is_none() {
                Self::advance_load_retirement(&mut cached);
            }
            Self::replace_external_auth_mirror(&mut source, store, mirror);
            Ok(self.publish_auth_locked(&mut cached, Some(auth)).0)
        })
        .map_err(RefreshTokenError::Transient)?;
        Self::trace_auth_publication(changed);
        Ok(())
    }

    fn validate_external_auth(
        &self,
        auth: &CodexAuth,
        source: &ExternalAuthSource,
    ) -> Result<(), RefreshTokenError> {
        let allowed_login_methods = self.allowed_login_methods();
        let result = validate_auth_restrictions(
            Some(&allowed_login_methods),
            self.effective_chatgpt_workspaces().as_deref(),
            auth,
        );
        match result {
            Ok(()) => Ok(()),
            Err(error) if source.is_runtime() => {
                Err(RefreshTokenError::Transient(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    AuthPolicyDenied(error),
                )))
            }
            Err(error) => Err(permanent_external_auth_error(error)),
        }
    }

    async fn refresh_and_persist_chatgpt_token(
        &self,
        attempted_auth: &CodexAuth,
        auth: &ChatgptAuth,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
        started: Instant,
    ) -> Result<(), RefreshTokenError> {
        let expected = auth.current_auth_json()
            .ok_or_else(|| std::io::Error::other("Token data is not available."))?;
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
            attempted_auth, auth, expected, &key, refresh_permit,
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
        attempted_auth: &CodexAuth,
        auth: &ChatgptAuth,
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
                    attempted_auth,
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
        auth: &ChatgptAuth,
        expected: &AuthDotJson,
    ) -> std::io::Result<bool> {
        let (generation, source) = self.external_auth_snapshot()
            .ok_or_else(|| std::io::Error::other("external auth lock is poisoned"))?;
        if source.is_some() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "authentication source changed"));
        }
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
        if current.resolved_mode() != AuthMode::Chatgpt
            || current.oauth_context != expected.oauth_context
            || tokens.account_id != predecessor.account_id
        {
            return Err(std::io::Error::other("managed credentials changed during refresh"));
        }
        validate_chatgpt_tokens(&tokens.access_token, Some(&tokens.refresh_token))?;
        let replaced_access = tokens.access_token != predecessor.access_token
            && usable_refresh_access_token(&tokens.access_token);
        let next = CodexAuth::Chatgpt(ChatgptAuth {
            state: ChatgptAuthState::new(current),
            storage: Arc::clone(auth.storage()),
            agent_identity_commit: Arc::new(Mutex::new(())),
        });
        validate_auth_restrictions(
            Some(&self.allowed_login_methods()),
            self.effective_chatgpt_workspaces().as_deref(),
            &next,
        ).map_err(|message| std::io::Error::new(
            std::io::ErrorKind::PermissionDenied, AuthPolicyDenied(message),
        ))?;
        self.with_current_external_auth(&generation, || {
            let mut cached = self.state.inner.write()
                .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
            Self::check_load_publication(&cached, started)?;
            let predecessor_is_current = matches!(cached.auth.as_ref(), Some(CodexAuth::Chatgpt(cached))
                if cached.storage.lifecycle_id() == auth.storage.lifecycle_id()
                    && cached.current_auth_json().as_ref()
                        .is_some_and(|cached| same_managed_oauth_predecessor(cached, expected)));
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
        })?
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
                matches!(auth, CodexAuth::Chatgpt(_))
                    && auth.lifecycle_id() == lifecycle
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

