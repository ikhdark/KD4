//! Shared login configuration, workspace restrictions and credential commit for
//! both browser callbacks and device codes.

use chrono::Utc;
use codex_protocol::auth::AuthMode;
use serde_json::Value as JsonValue;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::auth::AuthDotJson;
use crate::auth::PreparedAuthCommit;
use crate::outbound_proxy::AuthRouteConfig;
use crate::success_page::LoginSuccessPage;
use crate::token_data::TokenData;
use crate::token_data::jwt_auth_claims;
use crate::token_data::parse_chatgpt_jwt_claims;

pub(super) const DEFAULT_ISSUER: &str = "https://auth.openai.com";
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
    context.endpoint("/oauth/token")?;
    opts.issuer = context.issuer;
    Ok(())
}

/// Persists exchanged credentials to CODEX_HOME/auth.json.
pub(crate) async fn persist_tokens_async(
    opts: &ServerOptions,
    id_token: String,
    access_token: String,
    refresh_token: String,
    prepared: Arc<PreparedAuthCommit>,
    admission: Option<Arc<std::sync::atomic::AtomicU8>>,
) -> io::Result<()> {
    // Reject incomplete credentials before the durable login commit can be admitted.
    crate::token_data::validate_chatgpt_tokens(&access_token, Some(&refresh_token))?;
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
