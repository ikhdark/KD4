//! Shared login configuration, workspace restrictions and credential commit for
//! both browser callbacks and device codes.

use chrono::Utc;
use codex_protocol::auth::AuthMode;
use serde_json::Value as JsonValue;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::auth::AuthDotJson;
use crate::auth::PreparedAuthCommit;
use crate::outbound_proxy::AuthRouteConfig;
use crate::success_page::LoginSuccessPage;
use crate::token_data::TokenData;
use crate::token_data::jwt_auth_claims;
use crate::token_data::parse_chatgpt_jwt_claims;
use crate::token_exchange::ExchangedTokens;

pub(super) const DEFAULT_ISSUER: &str = "https://auth.openai.com";
/// Paths of the issuer's endpoints, for the default issuer and any stored one.
pub(super) const TOKEN_ENDPOINT_PATH: &str = "/oauth/token";
pub(super) const REVOKE_ENDPOINT_PATH: &str = "/oauth/revoke";
pub(super) const DEFAULT_PORT: u16 = 1455;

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
    pub auth_route_config: AuthRouteConfig,
}

impl ServerOptions {
    /// Creates a server configuration with the default issuer and port.
    pub fn new(
        codex_home: PathBuf,
        client_id: String,
        forced_chatgpt_workspace_id: Option<Vec<String>>,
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
            auth_route_config,
        }
    }
}

pub(crate) fn normalize_login_options(opts: &mut ServerOptions) -> io::Result<()> {
    let issuer = url::Url::parse(&opts.issuer)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid OAuth issuer"))?;
    let context = crate::auth::OAuthContext {
        issuer: issuer.as_str().trim_end_matches('/').to_owned(),
        client_id: opts.client_id.clone(),
    };
    context.endpoint(TOKEN_ENDPOINT_PATH)?;
    opts.issuer = context.issuer;
    Ok(())
}

/// Browser cancellation and credential commit compete for one irreversible claim.
/// Device-code login is admitted separately by its caller before persistence.
#[derive(Debug, Default)]
pub(crate) struct LoginAdmission(AtomicBool);

impl LoginAdmission {
    pub(crate) fn try_claim(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// Persists exchanged credentials to CODEX_HOME/auth.json.
pub(crate) async fn persist_tokens_async(
    opts: &ServerOptions,
    tokens: ExchangedTokens,
    prepared: Arc<PreparedAuthCommit>,
    admission: Option<Arc<LoginAdmission>>,
) -> io::Result<()> {
    let ExchangedTokens {
        id_token,
        access_token,
        refresh_token,
    } = tokens;
    // Reject incomplete credentials before the durable login commit can be admitted.
    crate::token_data::validate_chatgpt_tokens(&access_token, &refresh_token)?;
    // Reuse existing synchronous logic but run it off the async runtime.
    let oauth_context = (opts.issuer != DEFAULT_ISSUER || opts.client_id != crate::auth::CLIENT_ID)
        .then(|| crate::auth::OAuthContext {
            issuer: opts.issuer.clone(),
            client_id: opts.client_id.clone(),
        });
    if let Some(context) = &oauth_context {
        context.endpoint(TOKEN_ENDPOINT_PATH)?;
    }
    tokio::task::spawn_blocking(move || {
        let id_token = parse_chatgpt_jwt_claims(&id_token).map_err(io::Error::other)?;
        let tokens = TokenData {
            account_id: id_token.chatgpt_account_id.clone(),
            id_token,
            access_token,
            refresh_token,
        };
        let auth = AuthDotJson {
            oauth_context,
            auth_mode: Some(AuthMode::Chatgpt),
            tokens: Some(tokens),
            last_refresh: Some(Utc::now()),
        };
        if admission.is_some_and(|admission| !admission.try_claim()) {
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

    if expected.iter().any(|workspace_id| workspace_id == actual) {
        Ok(())
    } else {
        Err(format!(
            "Login is restricted to workspace id(s) {}.",
            expected.join(", ")
        ))
    }
}
