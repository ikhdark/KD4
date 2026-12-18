//! Serialize managed refreshes and commit rotations before releasing the refresh permit.
//! The OAuth wire protocol lives in `auth::refresh`.

use chrono::Utc;
use codex_protocol::auth::RefreshTokenFailedError;
use codex_protocol::auth::RefreshTokenFailedReason;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use thiserror::Error;
use tokio::sync::OwnedSemaphorePermit;

use super::AuthDotJson;
use super::AuthManager;
use super::CodexAuth;
use super::REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE;
use super::ReloadOutcome;
use super::credentials::ChatgptAuthState;
use super::policy::AuthPolicyDenied;
use super::policy::validate_auth_restrictions;
use crate::auth::refresh::MalformedRefreshResponse;
use crate::auth::refresh::OAuthRefreshAuthority;
use crate::auth::refresh::OAuthRefreshRequestError;
use crate::auth::refresh::REFRESH_TOKEN_UNKNOWN_MESSAGE;
use crate::auth::refresh::RefreshResponse;
use crate::auth::refresh::malformed_refresh_response;
use crate::auth::refresh::request_chatgpt_token_refresh;
use crate::auth::refresh::usable_refresh_access_token;
use crate::auth::storage::AuthStorage;
use crate::auth::storage::same_managed_oauth_predecessor;
use crate::token_data::TokenData;
use crate::token_data::validate_chatgpt_tokens;

const CHATGPT_TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
const MANAGED_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Error)]
pub enum RefreshTokenError {
    #[error("{0}")]
    Permanent(#[from] RefreshTokenFailedError),
    #[error(transparent)]
    Transient(#[from] std::io::Error),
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

#[derive(Clone)]
pub(super) struct AuthScopedRefreshFailure {
    auth: CodexAuth,
    managed: Option<ManagedRefreshKey>,
    recheck_managed_successor: bool,
    pub(super) error: RefreshTokenFailedError,
}

impl AuthScopedRefreshFailure {
    pub(super) fn matches(&self, auth: &CodexAuth) -> bool {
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

pub(super) struct ManagedRefreshOutcome {
    key: ManagedRefreshKey,
    completed_at: Instant,
    error: Option<Arc<std::io::Error>>,
}

pub(super) struct PendingRotation {
    auth: CodexAuth,
    expected: AuthDotJson,
    response: RefreshResponse,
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

impl AuthManager {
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

    /// Attempt to refresh the token by first performing a guarded reload from
    /// the active auth source. If the loaded token differs from the cached token,
    /// we can assume that the source already refreshed it. Otherwise, ask the
    /// token authority to refresh.
    pub async fn refresh_token(&self) -> Result<(), RefreshTokenError> {
        self.refresh_token_internal(/*proactive*/ false).await
    }

    pub(super) async fn refresh_token_internal(&self, proactive: bool) -> Result<(), RefreshTokenError> {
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
                tracing::info!(target: "codex_login::auth::manager", "Skipping token refresh because auth changed after guarded reload.");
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

    pub(super) async fn refresh_token_from_snapshot(
        &self,
        snapshot: Option<CodexAuth>,
        refresh_permit: &Arc<OwnedSemaphorePermit>,
        started: Instant,
    ) -> Result<(), RefreshTokenError> {
        if self.commit_pending_rotation(refresh_permit).await? {
            return Ok(());
        }
        tracing::info!(target: "codex_login::auth::manager", "Refreshing token");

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
    pub(super) fn clear_managed_refresh_outcome(&self) {
        if let Ok(mut outcome) = self.state.managed_refresh_outcome.lock() {
            *outcome = None;
        }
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
                let retry_key = if error.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<MalformedRefreshResponse>) {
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
