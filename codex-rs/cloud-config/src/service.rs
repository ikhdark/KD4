//! Cloud config bundle lifecycle orchestration.
//!
//! Each loader retains one authenticated startup snapshot. Disk bundles are not
//! policy authority: the backend does not yet supply a verifiable signed envelope.

use crate::backend::BackendBundleClient;
use crate::backend::BundleRequestError;
use crate::backend::RetryableFailureKind;
use crate::metrics::emit_fetch_attempt_metric;
use crate::metrics::emit_fetch_final_metric;
use crate::metrics::emit_load_metric;
use crate::validation::validate_bundle;
use codex_client::capped_backoff;
use codex_config::AbsolutePathBuf;
use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use codex_protocol::account::PlanType;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::time::sleep;
use tokio::time::timeout_at;

pub(crate) const CLOUD_CONFIG_BUNDLE_TIMEOUT: Duration = Duration::from_secs(15);
const CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS: usize = 5;
// A blocking validation that has already started cannot be cancelled. Keep its
// permit until the worker exits, including after the startup observer times out.
static BUNDLE_VALIDATION_SLOTS: Semaphore = Semaphore::const_new(2);
const STARTUP_TRIGGER: &str = "startup";

#[derive(Default)]
struct FetchProgress {
    attempt: usize,
    request_count: usize,
    last_status_code: Option<u16>,
    phase: &'static str,
    failure_reason: &'static str,
}

impl FetchProgress {
    fn request_started(&mut self, attempt: usize) {
        self.attempt = attempt;
        self.request_count += 1;
        self.phase = "request";
    }
}

fn timeout_error(timeout: Duration) -> CloudConfigBundleLoadError {
    CloudConfigBundleLoadError::new(
        CloudConfigBundleLoadErrorCode::Timeout,
        None,
        format!(
            "timed out waiting for cloud config bundle after {}s",
            timeout.as_secs()
        ),
    )
}
const CLOUD_CONFIG_BUNDLE_LOAD_FAILED_MESSAGE: &str =
    "Failed to load cloud config bundle (workspace-managed policies).";
const CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE: &str = concat!(
    "Your authentication session could not be refreshed automatically. ",
    "Please log out and sign in again."
);

// Keep this service's retry policy without depending on the core agent harness.
fn backoff(attempt: u64) -> Duration {
    capped_backoff(
        Duration::from_millis(200),
        attempt.max(1),
        Duration::from_secs(30),
    )
}

fn cloud_config_eligible_auth(auth: &CodexAuth) -> bool {
    let Some(plan_type) = auth.account_plan_type() else {
        return false;
    };
    auth.uses_codex_backend()
        && (plan_type.is_business_like()
            || matches!(plan_type, PlanType::Enterprise | PlanType::Edu))
}

fn policy_auth_unavailable() -> CloudConfigBundleLoadError {
    CloudConfigBundleLoadError::new(
        CloudConfigBundleLoadErrorCode::Internal,
        None,
        "could not read authentication state while loading managed policy",
    )
}

fn optional_bundle(bundle: CloudConfigBundle) -> Option<CloudConfigBundle> {
    if bundle.is_empty() {
        None
    } else {
        Some(bundle)
    }
}

enum UnauthorizedRecoveryAction {
    RetrySameAttempt,
    RetryNextAttempt,
}

pub(crate) struct CloudConfigBundleService {
    auth_manager: Arc<AuthManager>,
    client: Arc<BackendBundleClient>,
    auth_epoch: Option<u64>,
    codex_home: AbsolutePathBuf,
    timeout: Duration,
}

impl Clone for CloudConfigBundleService {
    fn clone(&self) -> Self {
        Self {
            auth_manager: Arc::clone(&self.auth_manager),
            client: Arc::clone(&self.client),
            auth_epoch: self.auth_epoch,
            codex_home: self.codex_home.clone(),
            timeout: self.timeout,
        }
    }
}

impl CloudConfigBundleService {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        client: Arc<BackendBundleClient>,
        codex_home: PathBuf,
        timeout: Duration,
    ) -> Self {
        let codex_home = AbsolutePathBuf::resolve_path_against_base(codex_home, "/");
        Self {
            auth_epoch: auth_manager
                .with_policy_identity(|identity| identity.current_epoch)
                .ok(),
            auth_manager,
            client,
            codex_home,
            timeout,
        }
    }

    pub(crate) fn validate_current(&self) -> Result<(), CloudConfigBundleLoadError> {
        self.publish_if_current(|| ())
    }

    pub(crate) fn publish_if_current<T>(
        &self,
        publish: impl FnOnce() -> T,
    ) -> Result<T, CloudConfigBundleLoadError> {
        let epoch = self.auth_epoch.ok_or_else(policy_auth_unavailable)?;
        self.auth_manager
            .with_policy_identity(|identity| {
                // Account ID completion also retires this exact-epoch loader.
                if identity.current_epoch != epoch {
                    return Err(CloudConfigBundleLoadError::new(
                        CloudConfigBundleLoadErrorCode::Auth,
                        None,
                        "authentication changed while loading managed policy; reload configuration",
                    ));
                }
                Ok(publish())
            })
            .map_err(|_| policy_auth_unavailable())?
    }

    pub(crate) async fn load_startup_bundle_with_timeout(
        &self,
    ) -> Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError> {
        let _timer =
            codex_otel::start_global_timer("codex.cloud_config_bundle.fetch.duration_ms", &[]);
        let started_at = Instant::now();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut progress = FetchProgress::default();
        let load_result =
            match timeout_at(deadline, self.load_startup_bundle(deadline, &mut progress)).await {
                Ok(result) if tokio::time::Instant::now() < deadline => result,
                Ok(_) | Err(_) => Err(timeout_error(self.timeout)),
            };
        if progress.request_count != 0 {
            let (outcome, reason, bundle) = match &load_result {
                Ok(bundle) => ("success", "none", bundle.as_ref()),
                Err(err) => (
                    "error",
                    if err.code() == CloudConfigBundleLoadErrorCode::Timeout {
                        "timeout"
                    } else {
                        progress.failure_reason
                    },
                    None,
                ),
            };
            emit_fetch_final_metric(
                STARTUP_TRIGGER,
                outcome,
                reason,
                progress.attempt,
                progress.request_count,
                progress.phase,
                progress.last_status_code,
                bundle,
            );
        }

        let result = match load_result {
            Ok(result) => result.and_then(optional_bundle),
            Err(err) => {
                if err.code() == CloudConfigBundleLoadErrorCode::Timeout {
                    tracing::error!("{err}");
                }
                emit_load_metric(STARTUP_TRIGGER, "error", None);
                return Err(err);
            }
        };

        match result.as_ref() {
            Some(bundle) => {
                tracing::info!(
                    elapsed_ms = started_at.elapsed().as_millis(),
                    config_fragments = bundle.config_toml.baseline.len()
                        + bundle.config_toml.enterprise_managed.len()
                        + bundle.config_toml.system_overlay.len(),
                    requirements_fragments = bundle.requirements_toml.baseline.len()
                        + bundle.requirements_toml.enterprise_managed.len()
                        + bundle.requirements_toml.system_overlay.len(),
                    "Cloud config bundle downloaded; effective validation pending"
                );
                emit_load_metric("startup", "candidate", Some(bundle));
            }
            None => {
                tracing::info!(
                    elapsed_ms = started_at.elapsed().as_millis(),
                    "Cloud config bundle load completed (none)"
                );
                emit_load_metric("startup", "candidate", /*bundle*/ None);
            }
        }

        Ok(result)
    }

    async fn load_startup_bundle(
        &self,
        deadline: tokio::time::Instant,
        progress: &mut FetchProgress,
    ) -> Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError> {
        self.validate_current()?;
        let auth = self.load_auth().await?;
        self.validate_current()?;
        let Some(auth) = auth else {
            return Ok(None);
        };
        if !cloud_config_eligible_auth(&auth) {
            return Ok(None);
        }

        self.fetch_remote_bundle_with_retries(auth, deadline, progress)
            .await
    }

    async fn load_auth(&self) -> Result<Option<CodexAuth>, CloudConfigBundleLoadError> {
        let manager = Arc::clone(&self.auth_manager);
        // Refresh can rotate a single-use credential. Startup's observation
        // timeout may stop waiting, but must not discard the replacement token.
        tokio::spawn(async move { manager.auth().await })
            .await
            .map_err(|error| {
                CloudConfigBundleLoadError::new(
                    CloudConfigBundleLoadErrorCode::Auth,
                    None,
                    format!("cloud config authentication task failed: {error}"),
                )
            })
    }

    async fn fetch_remote_bundle_with_retries(
        &self,
        mut auth: CodexAuth,
        deadline: tokio::time::Instant,
        progress: &mut FetchProgress,
    ) -> Result<Option<CloudConfigBundle>, CloudConfigBundleLoadError> {
        let mut attempt = 1;
        let mut auth_recovery = self.auth_manager.unauthorized_recovery();

        while attempt <= CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS {
            // Bind before validating the service epoch so a same-account
            // logout/login cannot rebase this retained loader onto new authority.
            let request_auth = codex_model_provider::auth_provider_from_auth_manager(
                Arc::clone(&self.auth_manager),
                &auth,
            );
            progress.phase = "auth_check";
            progress.failure_reason = "auth_epoch_changed";
            self.validate_current()?;
            self.check_deadline(deadline)?;
            progress.request_started(attempt);
            match self.client.get_bundle(Arc::clone(&request_auth)).await {
                Ok(bundle) => {
                    progress.last_status_code = None;
                    emit_fetch_attempt_metric(STARTUP_TRIGGER, attempt, "success", None);
                    return self
                        .validate_remote_bundle(deadline, progress, bundle)
                        .await
                        .map(Some);
                }
                Err(BundleRequestError::Retryable(status)) => {
                    progress.last_status_code = status.status_code();
                    progress.phase = "retry_backoff";
                    if self
                        .retry_after_request_failure(STARTUP_TRIGGER, attempt, status)
                        .await
                    {
                        attempt += 1;
                        continue;
                    }
                }
                Err(BundleRequestError::Terminal(error)) => {
                    progress.last_status_code = error.status_code();
                    progress.failure_reason = "terminal_request";
                    emit_fetch_attempt_metric(
                        STARTUP_TRIGGER,
                        attempt,
                        "error",
                        error.status_code(),
                    );
                    return Err(error);
                }
                Err(BundleRequestError::Unauthorized {
                    status_code,
                    message,
                }) => {
                    progress.last_status_code = status_code;
                    progress.phase = "auth_recovery";
                    progress.failure_reason = "auth_recovery_failed";
                    match self
                        .handle_unauthorized(
                            &mut auth,
                            &mut auth_recovery,
                            request_auth.auth_recovery_revision(),
                            attempt,
                            status_code,
                            &message,
                            progress,
                        )
                        .await?
                    {
                        UnauthorizedRecoveryAction::RetrySameAttempt => continue,
                        UnauthorizedRecoveryAction::RetryNextAttempt => {
                            attempt += 1;
                            continue;
                        }
                    }
                }
            }

            break;
        }

        progress.failure_reason = "request_retry_exhausted";
        tracing::error!("{CLOUD_CONFIG_BUNDLE_LOAD_FAILED_MESSAGE}");
        Err(CloudConfigBundleLoadError::new(
            CloudConfigBundleLoadErrorCode::RequestFailed,
            progress.last_status_code,
            CLOUD_CONFIG_BUNDLE_LOAD_FAILED_MESSAGE,
        ))
    }

    fn check_deadline(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<(), CloudConfigBundleLoadError> {
        if tokio::time::Instant::now() >= deadline {
            return Err(timeout_error(self.timeout));
        }
        Ok(())
    }

    async fn validate_remote_bundle(
        &self,
        deadline: tokio::time::Instant,
        progress: &mut FetchProgress,
        bundle: CloudConfigBundle,
    ) -> Result<CloudConfigBundle, CloudConfigBundleLoadError> {
        progress.phase = "validation";
        self.validate_current()?;
        let permit = BUNDLE_VALIDATION_SLOTS
            .acquire()
            .await
            .expect("the process-wide validation semaphore is never closed");
        self.check_deadline(deadline)?;
        self.validate_current()?;

        let service = self.clone();
        let validated = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            service.check_deadline(deadline)?;
            service.validate_current()?;
            validate_bundle(&bundle, &service.codex_home)?;
            Ok(bundle)
        })
        .await
        .map_err(|err| {
            progress.failure_reason = "validation_worker_failed";
            CloudConfigBundleLoadError::new(
                CloudConfigBundleLoadErrorCode::Internal,
                None,
                format!("cloud config bundle validation task failed: {err}"),
            )
        })?;
        let bundle = validated.inspect_err(|error: &CloudConfigBundleLoadError| {
            if error.code() == CloudConfigBundleLoadErrorCode::InvalidBundle {
                progress.failure_reason = "invalid_bundle";
            }
        })?;

        progress.phase = "publication";
        // Keep the exact auth fence, and never admit a late validation result.
        // The loader fences publication separately.
        self.publish_if_current(|| {
            self.check_deadline(deadline)?;
            Ok(bundle)
        })?
    }

    async fn retry_after_request_failure(
        &self,
        trigger: &'static str,
        attempt: usize,
        status: RetryableFailureKind,
    ) -> bool {
        let status_code = status.status_code();
        emit_fetch_attempt_metric(trigger, attempt, "error", status_code);
        if attempt < CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS {
            tracing::warn!(
                status = ?status,
                attempt,
                max_attempts = CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS,
                "Failed to fetch cloud config bundle; retrying"
            );
            let local_deadline = tokio::time::Instant::now() + backoff(attempt as u64);
            let deadline = status.retry_after()
                .map_or(local_deadline, |advice| local_deadline.max(advice.deadline()));
            // The enclosing startup deadline remains authoritative. Advice
            // beyond it exhausts that budget instead of causing an early retry.
            tokio::time::sleep_until(deadline).await;
            true
        } else {
            false
        }
    }

    async fn handle_unauthorized(
        &self,
        auth: &mut CodexAuth,
        auth_recovery: &mut UnauthorizedRecovery,
        rejected_revision: Option<u64>,
        attempt: usize,
        status_code: Option<u16>,
        message: &str,
        progress: &mut FetchProgress,
    ) -> Result<UnauthorizedRecoveryAction, CloudConfigBundleLoadError> {
        emit_fetch_attempt_metric(STARTUP_TRIGGER, attempt, "unauthorized", status_code);
        if auth_recovery.has_next() {
            tracing::warn!(
                attempt,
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
                Ok(_) => {
                    let refreshed_auth = self.load_auth().await?;
                    self.validate_current()?;
                    let Some(refreshed_auth) = refreshed_auth else {
                        tracing::error!(
                            "Auth recovery succeeded but no auth is available for cloud config bundle"
                        );
                        progress.failure_reason = "auth_recovery_missing_auth";
                        return Err(CloudConfigBundleLoadError::new(
                            CloudConfigBundleLoadErrorCode::Auth,
                            status_code,
                            CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE,
                        ));
                    };
                    *auth = refreshed_auth;
                    if !cloud_config_eligible_auth(auth) {
                        progress.failure_reason = "auth_recovery_ineligible";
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
                        error = %failed,
                        "Failed to recover from unauthorized cloud config bundle request"
                    );
                    progress.failure_reason = "auth_recovery_unrecoverable";
                    return Err(CloudConfigBundleLoadError::new(
                        CloudConfigBundleLoadErrorCode::Auth,
                        status_code,
                        failed.message,
                    ));
                }
                Err(RefreshTokenError::Transient(recovery_err)) => {
                    if attempt < CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS {
                        tracing::warn!(
                            error = %recovery_err,
                            attempt,
                            max_attempts = CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS,
                            "Failed to recover from unauthorized cloud config bundle request; retrying"
                        );
                        progress.phase = "auth_recovery_backoff";
                        sleep(backoff(attempt as u64)).await;
                    }
                    return Ok(UnauthorizedRecoveryAction::RetryNextAttempt);
                }
            }
        }

        tracing::warn!(
            error = %message,
            "Cloud config bundle request was unauthorized and no auth recovery is available"
        );
        progress.failure_reason = "auth_recovery_unavailable";
        Err(CloudConfigBundleLoadError::new(
            CloudConfigBundleLoadErrorCode::Auth,
            status_code,
            CLOUD_CONFIG_BUNDLE_AUTH_RECOVERY_FAILED_MESSAGE,
        ))
    }
}

