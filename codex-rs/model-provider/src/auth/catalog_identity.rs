//! One catalog key for cache lookups, discovery and request validation.

use codex_login::AuthManager;
use codex_login::CodexAuth;
use sha2::Digest;
use sha2::Sha256;

use super::ProviderAccountScope;

const MODELS_CACHE_AUTH_SCOPE_DOMAIN: &[u8] = b"CODEX_MODELS_CACHE_AUTH_SCOPE_V1\0";

/// Base of the service whose catalog and requests this account authority uses.
/// Catalog snapshots are scoped to it, so a loopback catalog never serves ChatGPT.
fn service_base_url(auth_manager: Option<&AuthManager>) -> &str {
    auth_manager
        .and_then(AuthManager::openai_base_url)
        .unwrap_or(codex_model_provider_info::CHATGPT_CODEX_BASE_URL)
}

/// Use the supplied snapshot, never a later credential read, for an in-flight request.
pub(crate) fn for_auth(auth: Option<&CodexAuth>, auth_manager: Option<&AuthManager>) -> String {
    let service_base_url = service_base_url(auth_manager);
    let auth_identity = auth_identity(auth, auth_manager);
    let mut hash = Sha256::new();
    // Do not confer Lite capability on snapshots cached before discovery verified it.
    hash.update(b"CODEX_MODELS_CACHE_CHATGPT_RESPONSES_LITE_V3\0");
    hash.update(service_base_url.as_bytes());
    hash.update([0]);
    hash.update(auth_identity.account_scope_digest.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hash.finalize();
    let mut identity = String::with_capacity(digest.len() * 2);
    for byte in digest {
        identity.push(char::from(HEX[usize::from(byte >> 4)]));
        identity.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    identity
}

/// Non-sensitive material incorporated into the complete model-cache identity.
struct ProviderCacheAuthIdentity {
    account_scope_digest: String,
}

/// Returns a stable digest of the supplied account/workspace
/// scope. Raw account and user identifiers never leave this function.
fn auth_identity(
    auth: Option<&CodexAuth>,
    auth_manager: Option<&AuthManager>,
) -> ProviderCacheAuthIdentity {
    let account_scope = ProviderAccountScope::from_auth(auth);
    let effective_chatgpt_workspaces = auth_manager
        .and_then(AuthManager::effective_chatgpt_workspaces)
        .map(|mut workspaces| {
            workspaces.sort();
            workspaces.dedup();
            workspaces
        });
    let canonical = serde_json::to_vec(&serde_json::json!({
        "version": 3,
        "auth_mode": account_scope.auth_mode,
        "account_id": account_scope.account_id,
        "chatgpt_user_id": account_scope.chatgpt_user_id,
        "account_plan_type": account_scope.account_plan_type,
        "workspace_account": account_scope.workspace_account,
        "fedramp_header": account_scope.fedramp_header,
        "credential_scope_digest": account_scope.credential_scope_digest,
        "effective_chatgpt_workspaces": effective_chatgpt_workspaces,
    }))
    .unwrap_or_else(|error| {
        let mut fallback = b"\0provider-auth-cache-identity-serialization-error:".to_vec();
        fallback.extend_from_slice(error.to_string().as_bytes());
        fallback
    });
    let mut hasher = Sha256::new();
    hasher.update(MODELS_CACHE_AUTH_SCOPE_DOMAIN);
    hasher.update(canonical);
    let account_scope_digest = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    ProviderCacheAuthIdentity {
        account_scope_digest,
    }
}
