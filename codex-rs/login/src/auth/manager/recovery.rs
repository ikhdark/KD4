//! Bounded 401 recovery tied to the identity and credential revision of the rejected request.

use std::sync::Arc;
use std::time::Instant;

use super::AuthManager;
use super::CodexAuth;
use super::REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE;
use super::RefreshTokenError;
use super::ReloadOutcome;

const RECOVERY_EXHAUSTED: &str = "No more recovery steps available.";

enum RecoveryAvailability {
    MissingAuth,
    Exhausted,
    Ready,
}

enum UnauthorizedRecoveryStep {
    Reload,
    RefreshToken,
    Done,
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

    fn availability(&self) -> RecoveryAvailability {
        if self.manager.auth_cached().is_none() {
            return RecoveryAvailability::MissingAuth;
        }
        match self.step {
            UnauthorizedRecoveryStep::Done => RecoveryAvailability::Exhausted,
            UnauthorizedRecoveryStep::Reload | UnauthorizedRecoveryStep::RefreshToken => {
                RecoveryAvailability::Ready
            }
        }
    }

    pub fn has_next(&self) -> bool {
        matches!(self.availability(), RecoveryAvailability::Ready)
    }

    pub fn unavailable_reason(&self) -> &'static str {
        match self.availability() {
            RecoveryAvailability::MissingAuth => "not_chatgpt_auth",
            RecoveryAvailability::Exhausted => "recovery_exhausted",
            RecoveryAvailability::Ready => "ready",
        }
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
            return Err(RefreshTokenError::permanent(RECOVERY_EXHAUSTED));
        }
        let (revision, _) = self.checked_snapshot()?;
        if rejected_revision != Some(revision) {
            return Ok(self.reuse_replacement());
        }

        match self.step {
            UnauthorizedRecoveryStep::Reload => {
                let changed = match self
                    .manager
                    .reload_if_account_id_matches(self.expected_account_id.as_deref())
                    .await?
                {
                    ReloadOutcome::ReloadedChanged => true,
                    ReloadOutcome::ReloadedNoChange => false,
                    ReloadOutcome::Skipped => return Err(self.account_changed()),
                };
                // Even an unchanged bearer can accompany a user or plan change.
                self.checked_snapshot()?;
                self.step = UnauthorizedRecoveryStep::RefreshToken;
                Ok(UnauthorizedRecoveryStepResult {
                    auth_state_changed: Some(changed),
                })
            }
            UnauthorizedRecoveryStep::RefreshToken => self.refresh_rejected(revision).await,
            UnauthorizedRecoveryStep::Done => {
                Err(RefreshTokenError::permanent(RECOVERY_EXHAUSTED))
            }
        }
    }

    fn account_changed(&mut self) -> RefreshTokenError {
        self.step = UnauthorizedRecoveryStep::Done;
        RefreshTokenError::permanent(REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE)
    }

    /// Use the same identity fence across reload, waiting for another
    /// refresh, and publishing a replacement.
    fn checked_snapshot(&mut self) -> Result<(u64, CodexAuth), RefreshTokenError> {
        let (epoch, revision, auth) = self.manager.refresh_auth_snapshot()?;
        if epoch == self.expected_epoch
            && let Some(auth) = auth
            && auth.get_account_id() == self.expected_account_id
        {
            Ok((revision, auth))
        } else {
            Err(self.account_changed())
        }
    }

    async fn refresh_rejected(
        &mut self,
        rejected_revision: u64,
    ) -> Result<UnauthorizedRecoveryStepResult, RefreshTokenError> {
        let started = Instant::now();
        let refresh_permit = self.manager.acquire_refresh_permit().await?;
        let (revision, auth) = self.checked_snapshot()?;
        if revision != rejected_revision {
            // A preceding recovery replaced the rejected credentials while we waited.
            return Ok(self.reuse_replacement());
        }
        self.manager
            .refresh_token_from_snapshot(Some(auth), &refresh_permit, started)
            .await?;
        let (next_revision, _) = self.checked_snapshot()?;
        if next_revision == revision {
            return Err(std::io::Error::other(
                "OAuth refresh did not replace the rejected request credentials",
            )
            .into());
        }
        self.step = UnauthorizedRecoveryStep::Done;
        Ok(UnauthorizedRecoveryStepResult {
            auth_state_changed: Some(true),
        })
    }

    fn reuse_replacement(&mut self) -> UnauthorizedRecoveryStepResult {
        self.step = match self.step {
            UnauthorizedRecoveryStep::Reload => UnauthorizedRecoveryStep::RefreshToken,
            UnauthorizedRecoveryStep::RefreshToken if !self.replacement_retried => {
                UnauthorizedRecoveryStep::RefreshToken
            }
            UnauthorizedRecoveryStep::RefreshToken | UnauthorizedRecoveryStep::Done => {
                UnauthorizedRecoveryStep::Done
            }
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

impl AuthManager {
    pub fn unauthorized_recovery(self: &Arc<Self>) -> UnauthorizedRecovery {
        UnauthorizedRecovery::new(Arc::clone(self))
    }
}
