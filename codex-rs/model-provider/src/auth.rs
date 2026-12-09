use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_api::AuthError;
use codex_api::AuthProvider;
use codex_api::SharedAuthProvider;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::account::PlanType;
use codex_protocol::auth::AuthMode;
use codex_protocol::error::CodexErr;
use http::HeaderMap;
use sha2::Digest;
use sha2::Sha256;

use crate::bearer_auth_provider::BearerAuthProvider;

const MODELS_CACHE_AUTH_SCOPE_DOMAIN: &[u8] = b"CODEX_MODELS_CACHE_AUTH_SCOPE_V1\0";
const MODELS_CACHE_CREDENTIAL_SCOPE_DOMAIN: &[u8] = b"CODEX_MODELS_CACHE_CREDENTIAL_SCOPE_V1\0";

/// Account-scoped request authority derived from the same auth snapshot used
/// to construct provider request headers.
///
/// This type deliberately has no `Debug` implementation: its raw values are
/// only transient digest input and must never be logged or persisted.
#[derive(Clone, Eq, PartialEq)]
struct ProviderAccountScope {
    auth_mode: Option<AuthMode>,
    account_id: Option<Vec<u8>>,
    chatgpt_user_id: Option<Vec<u8>>,
    account_plan_type: Option<PlanType>,
    workspace_account: Option<bool>,
    fedramp_header: Option<Vec<u8>>,
    credential_scope_digest: Option<Vec<u8>>,
}

impl ProviderAccountScope {
    fn from_auth(auth: Option<&CodexAuth>) -> Self {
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

fn credential_scope_digest(credential: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(MODELS_CACHE_CREDENTIAL_SCOPE_DOMAIN);
    hasher.update(credential);
    hasher.finalize().to_vec()
}

/// Non-sensitive material incorporated into the complete model-cache identity.
pub(crate) struct ProviderCacheAuthIdentity {
    pub(crate) account_scope_digest: String,
}

/// Returns a stable digest of the current authoritative account/workspace
/// scope. Raw account and user identifiers never leave this function.
pub(crate) fn provider_cache_auth_identity(
    auth_manager: Option<&AuthManager>,
) -> ProviderCacheAuthIdentity {
    let auth = auth_manager.and_then(AuthManager::auth_cached);
    provider_cache_auth_identity_for_auth(auth.as_ref(), auth_manager)
}

pub(crate) fn provider_cache_auth_identity_for_auth(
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

/// Provider auth resolved for a request.
#[derive(Clone)]
pub struct ResolvedProviderAuth {
    pub auth: SharedAuthProvider,
    /// Authority lifecycle captured by this exact request auth wrapper.
    pub policy_epoch: Option<u64>,
}

struct AuthManagerAuthProvider {
    auth_manager: Arc<AuthManager>,
    // Startup auth is only the account-scoped identity anchor. Request
    // headers always come from the current AuthManager snapshot below.
    expected_scope: ProviderAccountScope,
    expected_epoch: u64,
    last_request_auth_revision: AtomicU64,
}

struct ManagedDispatchGuard {
    manager: Arc<AuthManager>,
    epoch: u64,
}

impl codex_http_client::RequestDispatchGuard for ManagedDispatchGuard {
    fn admit(&self, dispatch: &mut dyn FnMut()) -> Result<(), String> {
        self.manager
            .with_usable_auth(self.epoch, |_, _, _| dispatch())
            .map_err(|error| error.to_string())
    }
}

impl AuthManagerAuthProvider {
    fn current_scope_auth(&self) -> Result<(u64, Option<CodexAuth>), AuthError> {
        self.auth_manager.check_auth_load()
            .map_err(|err| AuthError::Build(err.to_string()))?;
        let (epoch, auth) = self.auth_manager.policy_auth_snapshot()
            .map_err(|err| AuthError::Build(err.to_string()))?;
        if epoch != self.expected_epoch
            || ProviderAccountScope::from_auth(auth.as_ref()) != self.expected_scope
        {
            return Err(AuthError::Build("authentication account scope changed or lifecycle invalidated; rebuild request state".into()));
        }
        Ok((epoch, auth))
    }

    fn with_projection<T>(
        &self,
        apply: impl FnOnce(&dyn AuthProvider, u64) -> Result<T, AuthError>,
    ) -> Result<T, AuthError> {
        self.auth_manager
            .with_usable_auth(self.expected_epoch, |auth, revision, _| {
                if ProviderAccountScope::from_auth(Some(auth)) != self.expected_scope {
                    return Err(AuthError::Build("authentication account scope changed or lifecycle invalidated; rebuild request state".into()));
                }
                let projection = auth_provider_from_auth(auth);
                apply(projection.as_ref(), revision)
            })
            .map_err(|err| AuthError::Build(err.to_string()))?
    }
}

impl AuthProvider for AuthManagerAuthProvider {
    fn try_add_connection_fingerprint_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> Result<(), AuthError> {
        self.with_projection(|projection, revision| {
            projection.try_add_connection_fingerprint_headers(headers)?;
            self.last_request_auth_revision.store(revision, Ordering::Release);
            Ok(())
        })
    }

    fn validate_auth_scope(&self) -> Result<(), AuthError> {
        self.current_scope_auth().map(drop)
    }

    fn auth_recovery_revision(&self) -> Option<u64> {
        Some(self.last_request_auth_revision.load(Ordering::Acquire))
    }

    fn dispatch_guard(&self) -> Option<Arc<dyn codex_http_client::RequestDispatchGuard>> {
        Some(Arc::new(ManagedDispatchGuard {
            manager: Arc::clone(&self.auth_manager),
            epoch: self.expected_epoch,
        }))
    }

    fn add_auth_headers(&self, headers: &mut HeaderMap) {
        if self.try_add_auth_headers(headers).is_err() {
            headers.remove(http::header::AUTHORIZATION);
            headers.remove("ChatGPT-Account-ID");
            headers.remove("X-OpenAI-Fedramp");
        }
    }

    fn auth_header_telemetry(&self) -> codex_api::AuthHeaderTelemetry {
        self.with_projection(|projection, _| Ok(projection.auth_header_telemetry()))
            .unwrap_or_default()
    }

    fn try_add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        self.with_projection(|projection, revision| {
            projection.try_add_auth_headers(headers)?;
            // A later rotation must not be refreshed for this request's rejection.
            self.last_request_auth_revision.store(revision, Ordering::Release);
            Ok(())
        })
    }
}

// Preserve token retrieval failures until the fallible dispatch boundary.
struct SnapshotBearerAuthProvider {
    auth: CodexAuth,
}

impl AuthProvider for SnapshotBearerAuthProvider {
    fn add_auth_headers(&self, headers: &mut HeaderMap) {
        let _ = self.try_add_auth_headers(headers);
    }

    fn try_add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        let token = self.auth.get_token().map_err(|error| {
            AuthError::Build(format!("failed to read authentication token: {error}"))
        })?;
        BearerAuthProvider {
            token: Some(token),
            account_id: self.auth.get_account_id(),
            is_fedramp_account: self.auth.is_fedramp_account(),
        }
        .try_add_auth_headers(headers)
    }
}

// A non-inference backend request can be explicitly unauthenticated.
#[derive(Clone, Debug)]
struct UnauthenticatedAuthProvider;

impl AuthProvider for UnauthenticatedAuthProvider {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) {}
}

pub fn unauthenticated_auth_provider() -> SharedAuthProvider {
    Arc::new(UnauthenticatedAuthProvider)
}

pub(crate) fn missing_codex_auth() -> CodexErr {
    std::io::Error::new(
        std::io::ErrorKind::NotConnected,
        "ChatGPT sign-in is required for Codex Responses",
    ).into()
}

/// Read a current account snapshot and verify that a concurrent account switch
/// did not leave the request holding credentials for the previous lifecycle.
pub(crate) async fn load_unscoped_provider_auth(
    manager: &Arc<AuthManager>,
) -> codex_protocol::error::Result<(Option<CodexAuth>, u64)> {
    let (initial_epoch, initial_auth) = manager.policy_auth_snapshot()?;
    let auth = manager.auth().await;
    manager.check_auth_load()?;
    let (epoch, current_auth) = manager.policy_auth_snapshot()?;
    if (initial_auth.is_some() && initial_epoch != epoch)
        || ProviderAccountScope::from_auth(auth.as_ref())
            != ProviderAccountScope::from_auth(current_auth.as_ref())
    {
        return Err(CodexErr::UnsupportedOperation(
            "authentication changed while preparing request; rebuild request state".into(),
        ));
    }
    Ok((auth, epoch))
}

/// Resolve auxiliary/catalog credentials once, without task identity bootstrap.
pub(crate) async fn resolve_unscoped_provider_auth(
    manager: Option<&Arc<AuthManager>>,
) -> codex_protocol::error::Result<(Option<CodexAuth>, SharedAuthProvider)> {
    let manager = manager.ok_or_else(missing_codex_auth)?;
    let (auth, epoch) = load_unscoped_provider_auth(manager).await?;
    let auth = auth.ok_or_else(missing_codex_auth)?;
    let resolved = resolve_provider_auth_for_account(manager, &auth, epoch)?;
    Ok((Some(auth), resolved))
}

pub(crate) fn resolve_provider_auth_for_scope(
    manager: &Arc<AuthManager>,
    auth: &CodexAuth,
    expected_epoch: u64,
) -> codex_protocol::error::Result<ResolvedProviderAuth> {
    Ok(ResolvedProviderAuth {
        auth: Arc::new(AuthManagerAuthProvider {
            auth_manager: Arc::clone(manager),
            expected_scope: ProviderAccountScope::from_auth(Some(auth)),
            expected_epoch,
            last_request_auth_revision: AtomicU64::new(u64::MAX),
        }),
        policy_epoch: Some(expected_epoch),
    })
}
/// Auxiliary APIs keep account/lifecycle fencing until dispatch.
pub(crate) fn resolve_provider_auth_for_account(
    manager: &Arc<AuthManager>,
    auth: &CodexAuth,
    expected_epoch: u64,
) -> codex_protocol::error::Result<SharedAuthProvider> {
    manager.check_auth_load()?;
    if manager.policy_auth_snapshot()?.0 != expected_epoch {
        return Err(CodexErr::UnsupportedOperation(
            "authentication changed while preparing request; rebuild request state".into(),
        ));
    }
    Ok(Arc::new(AuthManagerAuthProvider {
        auth_manager: Arc::clone(manager),
        expected_scope: ProviderAccountScope::from_auth(Some(auth)),
        expected_epoch,
        last_request_auth_revision: AtomicU64::new(u64::MAX),
    }))
}

/// Builds request-header auth for a first-party Codex auth snapshot.
pub fn auth_provider_from_auth(auth: &CodexAuth) -> SharedAuthProvider {
    Arc::new(SnapshotBearerAuthProvider { auth: auth.clone() })
}

/// Builds request-header auth that reads the current managed auth snapshot on
/// every request while remaining scoped to the expected auth identity.
///
/// Callers with account-scoped state should pass the same snapshot that keyed
/// that state so a later account switch cannot reuse it.
pub fn auth_provider_from_auth_manager(
    auth_manager: Arc<AuthManager>,
    expected_auth: &CodexAuth,
) -> SharedAuthProvider {
    auth_scope_from_auth_manager(auth_manager, Some(expected_auth))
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
    Arc::new(AuthManagerAuthProvider {
        auth_manager,
        expected_scope: ProviderAccountScope::from_auth(expected_auth),
        expected_epoch,
        last_request_auth_revision: AtomicU64::new(u64::MAX),
    })
}

