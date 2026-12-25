//! Owns the account identity that a provider request is bound to.

use std::sync::Arc;

use codex_api::SharedAuthProvider;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::account::PlanType;
use codex_protocol::auth::AuthMode;
use sha2::Digest;
use sha2::Sha256;

use super::AuthManagerAuthProvider;

const MODELS_CACHE_CREDENTIAL_SCOPE_DOMAIN: &[u8] = b"CODEX_MODELS_CACHE_CREDENTIAL_SCOPE_V1\0";

/// Account-scoped request authority derived from the same auth snapshot used
/// to construct provider request headers.
///
/// This type deliberately has no `Debug` implementation: its raw values are
/// only transient digest input and must never be logged or persisted.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct ProviderAccountScope {
    pub(super) auth_mode: Option<AuthMode>,
    pub(super) account_id: Option<Vec<u8>>,
    pub(super) chatgpt_user_id: Option<Vec<u8>>,
    pub(super) account_plan_type: Option<PlanType>,
    pub(super) workspace_account: Option<bool>,
    pub(super) fedramp_header: Option<Vec<u8>>,
    pub(super) credential_scope_digest: Option<Vec<u8>>,
}

impl ProviderAccountScope {
    pub(super) fn from_auth(auth: Option<&CodexAuth>) -> Self {
        let Some(auth) = auth else {
            return Self {
                auth_mode: None,
                account_id: None,
                chatgpt_user_id: None,
                account_plan_type: None,
                workspace_account: None,
                fedramp_header: None,
                credential_scope_digest: None,
            };
        };

        let account_id = auth.get_account_id().map(String::into_bytes);
        let fedramp_header = auth.is_fedramp_account().then(|| b"true".to_vec());
        let workspace_account = Some(auth.is_workspace_account());
        let chatgpt_user_id = auth.get_chatgpt_user_id().map(String::into_bytes);
        let credential_scope_digest = if account_id.is_none() && chatgpt_user_id.is_none() {
            auth.get_token()
                .ok()
                .map(|token| credential_scope_digest(token.as_bytes()))
        } else {
            None
        };

        let credential_scope_digest = auth
            .lifecycle_id()
            .map(|lifecycle| crate::auth::credential_scope_digest(lifecycle.as_bytes()))
            .or(credential_scope_digest);
        Self {
            auth_mode: Some(auth.auth_mode()),
            account_id,
            chatgpt_user_id,
            account_plan_type: auth.account_plan_type(),
            workspace_account,
            fedramp_header,
            credential_scope_digest,
        }
    }
}

pub(super) fn credential_scope_digest(credential: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(MODELS_CACHE_CREDENTIAL_SCOPE_DOMAIN);
    hasher.update(credential);
    hasher.finalize().to_vec()
}

/// Bind retained metadata to an auth snapshot, including logged-out absence.
/// This shares the request provider's account/epoch owner but mints no headers.
pub fn auth_scope_from_auth_manager(
    auth_manager: Arc<AuthManager>,
    expected_auth: Option<&CodexAuth>,
) -> SharedAuthProvider {
    let expected_epoch = auth_manager
        .policy_auth_snapshot()
        .map(|(epoch, _)| epoch)
        .unwrap_or(u64::MAX);
    AuthManagerAuthProvider::bind(auth_manager, expected_auth, expected_epoch)
}
