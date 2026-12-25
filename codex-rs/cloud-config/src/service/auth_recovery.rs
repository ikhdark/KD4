//! Owns recovery when the backend rejects the credential for a bundle request.

use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use tokio::time::sleep;

use crate::metrics::FetchFailure;
use crate::metrics::FetchPhase;
use crate::metrics::FetchProgress;
use super::CloudConfigBundleService;
use super::cloud_config_eligible_auth;
use super::retry_pacing::CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS;
use super::retry_pacing::backoff;

const CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE: &str = concat!(
    "Your authentication session could not be refreshed automatically. ",
    "Please log out and sign in again."
);

pub(super) enum UnauthorizedRecoveryAction {
    RetrySameAttempt,
    RetryNextAttempt,
}

impl CloudConfigBundleService {
    pub(super) async fn handle_unauthorized(
        &self,
        (auth, auth_recovery): (&mut CodexAuth, &mut UnauthorizedRecovery),
        rejected_revision: Option<u64>,
        attempt: usize,
        status_code: Option<u16>,
        message: &str,
        progress: &mut FetchProgress,
    ) -> Result<UnauthorizedRecoveryAction, CloudConfigBundleLoadError> {
        while auth_recovery.has_next() {
            tracing::warn!(
                target: super::LOG_TARGET, attempt,
                max_attempts = CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS,
                "Cloud config bundle request was unauthorized; attempting auth recovery"
            );
            let mut owned_recovery = std::mem::replace(
                auth_recovery,
                self.auth_manager.unauthorized_recovery(),
            );
            let rejected_auth = auth.clone();
            let (completed_recovery, recovery) = tokio::spawn(async move {
                let result = match rejected_revision {
                    Some(revision) => owned_recovery
                        .next_with_auth_revision(revision, Some(&rejected_auth))
                        .await,
                    None => owned_recovery.next_with_auth(&rejected_auth).await,
                };
                (owned_recovery, result)
            })
            .await
            .map_err(|error| {
                CloudConfigBundleLoadError::new(
                    CloudConfigBundleLoadErrorCode::Auth,
                    status_code,
                    format!("cloud config auth recovery task failed: {error}"),
                )
            })?;
            *auth_recovery = completed_recovery;
            match recovery {
                // The reload found the credential that was just refused.
                Ok(step) if step.auth_state_changed() == Some(false) && auth_recovery.has_next() => {}
                Ok(_) => {
                    let refreshed_auth = self.load_auth().await?;
                    self.validate_current()?;
                    let Some(refreshed_auth) = refreshed_auth else {
                        tracing::error!(
                            target: super::LOG_TARGET, "Auth recovery succeeded but no auth is available for cloud config bundle"
                        );
                        progress.failure_reason = FetchFailure::AuthRecoveryMissingAuth;
                        return Err(CloudConfigBundleLoadError::new(
                            CloudConfigBundleLoadErrorCode::Auth,
                            status_code,
                            CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE,
                        ));
                    };
                    *auth = refreshed_auth;
                    if !cloud_config_eligible_auth(auth) {
                        progress.failure_reason = FetchFailure::AuthRecoveryIneligible;
                        return Err(CloudConfigBundleLoadError::new(
                            CloudConfigBundleLoadErrorCode::Auth,
                            status_code,
                            "auth recovery changed managed policy eligibility",
                        ));
                    }
                    return Ok(UnauthorizedRecoveryAction::RetrySameAttempt);
                }
                Err(RefreshTokenError::Permanent(failed)) => {
                    tracing::warn!(
                        target: super::LOG_TARGET, error = %failed,
                        "Failed to recover from unauthorized cloud config bundle request"
                    );
                    progress.failure_reason = FetchFailure::AuthRecoveryUnrecoverable;
                    return Err(CloudConfigBundleLoadError::new(
                        CloudConfigBundleLoadErrorCode::Auth,
                        status_code,
                        failed.message,
                    ));
                }
                Err(RefreshTokenError::Transient(recovery_err)) => {
                    if attempt < CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS {
                        tracing::warn!(
                            target: super::LOG_TARGET, error = %recovery_err,
                            attempt,
                            max_attempts = CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS,
                            "Failed to recover from unauthorized cloud config bundle request; retrying"
                        );
                        progress.phase = FetchPhase::AuthRecoveryBackoff;
                        sleep(backoff(attempt as u64)).await;
                    }
                    return Ok(UnauthorizedRecoveryAction::RetryNextAttempt);
                }
            }
        }

        tracing::warn!(
            target: super::LOG_TARGET, error = %message,
            "Cloud config bundle request was unauthorized and no auth recovery is available"
        );
        progress.failure_reason = FetchFailure::AuthRecoveryUnavailable;
        Err(CloudConfigBundleLoadError::new(
            CloudConfigBundleLoadErrorCode::Auth,
            status_code,
            CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE,
        ))
    }
}
