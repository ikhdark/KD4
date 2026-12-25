//! The cached identity: its lock, epochs, snapshots and publication under that lock.

mod credential_load;
mod credentials;
mod policy;
mod recovery;
mod retirement;
mod rotation;

use codex_config::ManagedAuthPolicy;
use codex_protocol::auth::AuthMode;
use codex_protocol::auth::RefreshTokenFailedError;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tracing::instrument;

pub use crate::auth::storage::AuthDotJson;
pub use crate::auth::storage::AuthFileSizeError;
pub use crate::auth::storage::OAuthContext;
use crate::outbound_proxy::AuthRouteConfig;
pub use credentials::CodexAuth;
pub(crate) use credentials::PreparedAuthCommit;
pub use credentials::load_auth_dot_json;
pub use policy::AuthConfig;
pub use policy::AuthManagerConfig;
pub use policy::enforce_login_restrictions;
pub use recovery::UnauthorizedRecovery;
pub use recovery::UnauthorizedRecoveryStepResult;
pub use retirement::logout;
pub use retirement::logout_with_revoke;
use rotation::AuthScopedRefreshFailure;
use rotation::ManagedRefreshOutcome;
use rotation::PendingRotation;
pub use rotation::RefreshTokenError;
use rotation::RefreshTrigger;
use credential_load::AuthLoadFailure;
use credential_load::ReloadOutcome;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE: &str = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.";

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

    fn read_cache(&self) -> std::io::Result<std::sync::RwLockReadGuard<'_, CachedAuth>> {
        self.state
            .inner
            .read()
            .map_err(|_| auth_lock_poisoned())
    }

    /// Identity/eligibility generation, independent of same-identity token rotation.
    pub fn policy_auth_snapshot(&self) -> std::io::Result<(u64, Option<CodexAuth>)> {
        let cached = self.read_cache()?;
        Ok((cached.policy_epoch, cached.auth.clone()))
    }

    /// Read the load result and identity in one publication. Unlike
    /// `policy_auth_snapshot`, never return an anchor from a failed load.
    pub fn checked_policy_auth_snapshot(&self) -> std::io::Result<(u64, Option<CodexAuth>)> {
        let cached = self.read_cache()?;
        Self::check_cached_auth_load(&cached)?;
        Ok((cached.policy_epoch, cached.auth.clone()))
    }

    /// Capture the credential revision under the same lock as its identity.
    fn refresh_auth_snapshot(&self) -> std::io::Result<(u64, u64, Option<CodexAuth>)> {
        let cached = self.read_cache()?;
        Ok((
            cached.policy_epoch,
            *self.state.auth_change_tx.borrow(),
            cached.auth.clone(),
        ))
    }

    /// Request credential revision, or None when this snapshot is already stale.
    /// Read the revision while holding the cache lock that publishes it.
    pub fn auth_revision_for_snapshot(&self, auth: &CodexAuth) -> Option<u64> {
        let cached = self.state.inner.read().ok()?;
        Self::auths_equal_for_refresh(Some(auth), cached.auth.as_ref())
            .then(|| *self.state.auth_change_tx.borrow())
    }

    /// Linearize a synchronous policy publication against identity transitions.
    /// The callback must not re-enter this manager or perform blocking work.
    pub fn with_policy_auth_epoch<T>(
        &self,
        epoch: u64,
        publish: impl FnOnce() -> T,
    ) -> std::io::Result<T> {
        let cached = self.read_cache()?;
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
        let cached = self.read_cache()?;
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
        let cached = self.read_cache()?;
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
            && let Err(err) = self.refresh_token_internal(RefreshTrigger::Proactive).await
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

    fn publish_auth_locked(&self, cached: &mut CachedAuth, auth: Option<CodexAuth>) -> (bool, bool) {
        cached.load_error = None;
        cached.load_publications += 1;
        if auth.is_none() {
            cached.last_load_retirement = cached.load_publications;
        }
        self.set_cached_auth_locked(cached, auth)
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

    /// Returns the auth mode of the current authentication.
    pub fn auth_mode(&self) -> Option<AuthMode> {
        self.auth_cached().as_ref().map(CodexAuth::auth_mode)
    }
    pub fn has_auth(&self) -> bool {
        self.auth_cached().is_some()
    }
}

fn auth_lock_poisoned() -> std::io::Error {
    std::io::Error::other("auth lock is poisoned")
}
