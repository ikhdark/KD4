//! Bounded 401 recovery tied to the identity and credential revision of the rejected request.

use codex_protocol::auth::RefreshTokenFailedError;
use codex_protocol::auth::RefreshTokenFailedReason;
use std::sync::Arc;
use std::time::Instant;

use super::AuthManager;
use super::CodexAuth;
use super::REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE;
use super::RefreshTokenError;
use super::ReloadOutcome;

fn permanent_auth_error(message: impl Into<String>) -> RefreshTokenError {
    RefreshTokenError::Permanent(RefreshTokenFailedError::new(
        RefreshTokenFailedReason::Other,
        message,
    ))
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

    pub fn has_next(&self) -> bool {
        self.manager.auth_cached().is_some() && !matches!(self.step, UnauthorizedRecoveryStep::Done)
    }

    pub fn unavailable_reason(&self) -> &'static str {
        if self.manager.auth_cached().is_none() {
            return "not_chatgpt_auth";
        }

        if matches!(self.step, UnauthorizedRecoveryStep::Done) {
            return "recovery_exhausted";
        }

        "ready"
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
            return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                RefreshTokenFailedReason::Other,
                "No more recovery steps available.",
            )));
        }

        let (current_epoch, current_revision, current_auth) = self.manager.recovery_auth_snapshot()?;
        if current_epoch != self.expected_epoch
            || current_auth.as_ref().and_then(CodexAuth::get_account_id)
                != self.expected_account_id
        {
            self.step = UnauthorizedRecoveryStep::Done;
            return Err(permanent_auth_error(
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
                            return Err(permanent_auth_error(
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
            UnauthorizedRecoveryStep::RefreshToken => {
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

impl AuthManager {
    pub fn unauthorized_recovery(self: &Arc<Self>) -> UnauthorizedRecovery {
        UnauthorizedRecovery::new(Arc::clone(self))
    }

    fn recovery_auth_snapshot(&self) -> std::io::Result<(u64, u64, Option<CodexAuth>)> {
        let cached = self.state.inner.read()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Ok((cached.policy_epoch, *self.state.auth_change_tx.borrow(), cached.auth.clone()))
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
            return Err(permanent_auth_error(
                REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE,
            ));
        }
        if rejected_revision.is_none_or(|revision| current_revision != revision) {
            // A preceding recovery replaced the rejected credentials while we
            // waited. Retry those credentials instead of rotating them again.
            // Identity/eligibility checks above must still run on this path.
            return Ok(false);
        }
        let managed = auth.is_some();
        self.refresh_token_from_snapshot(auth, &refresh_permit, started)
            .await?;
        if managed {
            let (next_epoch, next_revision, _) = self.recovery_auth_snapshot()?;
            if next_epoch != epoch {
                return Err(permanent_auth_error(REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE));
            }
            if next_revision == current_revision {
                return Err(std::io::Error::other(
                    "OAuth refresh did not replace the rejected request credentials",
                ).into());
            }
        }
        Ok(true)
    }
}
