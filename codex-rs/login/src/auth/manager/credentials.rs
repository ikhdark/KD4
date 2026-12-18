//! Stored ChatGPT credentials, their immutable request snapshots and refresh eligibility.

use chrono::Utc;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::auth::AuthMode;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use super::AuthDotJson;
use super::AuthManager;
use crate::auth::storage::AuthStorage;
use crate::auth::storage::create_auth_storage;
use crate::token_data::TokenData;
use crate::token_data::access_token_expiration;
use crate::token_data::validate_chatgpt_tokens;

const TOKEN_REFRESH_INTERVAL: i64 = 8;
const CHATGPT_ACCESS_TOKEN_REFRESH_WINDOW_MINUTES: i64 = 5;

/// The signed-in ChatGPT account: the only authentication source. Its OAuth
/// tokens persist in `CODEX_HOME/auth.json` and are renewed at the issuer that
/// granted them. Requests carry the access token as a bearer credential and
/// the account id as `ChatGPT-Account-ID`.
#[derive(Debug, Clone)]
pub struct CodexAuth {
    pub(super) state: ChatgptAuthState,
    pub(super) storage: Arc<AuthStorage>,
}

#[derive(Debug, Clone)]
pub(super) struct ChatgptAuthState {
    auth_dot_json: Arc<Mutex<Arc<AuthDotJson>>>,
    // Refresh constructs a new state, so the expiry is stable per snapshot.
    access_expiration: Arc<OnceLock<Result<Option<chrono::DateTime<Utc>>, crate::token_data::IdTokenInfoError>>>,
}

impl ChatgptAuthState {
    pub(super) fn new(auth: AuthDotJson) -> Self {
        Self {
            auth_dot_json: Arc::new(Mutex::new(Arc::new(auth))),
            access_expiration: Arc::new(OnceLock::new()),
        }
    }

    pub(super) fn snapshot(&self) -> Arc<AuthDotJson> {
        #[expect(clippy::unwrap_used)]
        Arc::clone(&self.auth_dot_json.lock().unwrap())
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

    pub(super) fn current_auth_json(&self) -> AuthDotJson {
        self.state.snapshot().as_ref().clone()
    }

    fn with_current_token_data<T>(&self, read: impl FnOnce(&TokenData) -> T) -> Option<T> {
        self.state.snapshot().tokens.as_ref().map(read)
    }

    /// Returns `None` if the stored token data is unavailable.
    pub(super) fn get_current_token_data(&self) -> Option<TokenData> {
        self.with_current_token_data(Clone::clone)
    }

    pub(super) fn storage(&self) -> &Arc<AuthStorage> {
        &self.storage
    }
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

pub(super) async fn load_auth(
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

impl AuthManager {
    pub(super) fn auths_equal_for_refresh(a: Option<&CodexAuth>, b: Option<&CodexAuth>) -> bool {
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

    pub(super) fn should_refresh_proactively(auth: &CodexAuth) -> bool {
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
}
