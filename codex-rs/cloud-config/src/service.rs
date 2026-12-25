//! Cloud config bundle lifecycle orchestration.
//!
//! Each loader retains one authenticated startup snapshot. Disk bundles are not
//! policy authority: the backend does not yet supply a verifiable signed envelope.

mod auth_recovery;
mod bundle_validation;
mod retry_pacing;

use crate::backend::BackendBundleClient;
use crate::backend::BundleRequestError;
use crate::metrics::FetchFailure;
use crate::metrics::FetchPhase;
use crate::metrics::FetchProgress;
use crate::metrics::emit_fetch_final_metric;
use crate::metrics::emit_load_metric;
use codex_config::AbsolutePathBuf;
use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::account::PlanType;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::time::timeout_at;
use auth_recovery::UnauthorizedRecoveryAction;
use retry_pacing::CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(crate) const CLOUD_CONFIG_BUNDLE_TIMEOUT: Duration = Duration::from_secs(15);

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

fn cloud_config_eligible_auth(auth: &CodexAuth) -> bool {
    let Some(plan_type) = auth.account_plan_type() else {
        return false;
    };
    plan_type.is_business_like() || matches!(plan_type, PlanType::Enterprise | PlanType::Edu)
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
        emit_fetch_final_metric(&progress, &load_result);

        let result = load_result.map(|bundle| bundle.and_then(optional_bundle));
        match &result {
            Err(err) => {
                if err.code() == CloudConfigBundleLoadErrorCode::Timeout {
                    tracing::error!("{err}");
                }
            }
            Ok(Some(bundle)) => {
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
            }
            Ok(None) => {
                tracing::info!(
                    elapsed_ms = started_at.elapsed().as_millis(),
                    "Cloud config bundle load completed (none)"
                );
            }
        }
        emit_load_metric(&result);
        result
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
            progress.phase = FetchPhase::AuthCheck;
            progress.failure_reason = FetchFailure::AuthEpochChanged;
            self.validate_current()?;
            self.check_deadline(deadline)?;
            progress.request_started(attempt);
            let response = self.client.get_bundle(Arc::clone(&request_auth)).await;
            progress.record_response(&response);
            match response {
                Ok(bundle) => {
                    return self
                        .validate_remote_bundle(deadline, progress, bundle)
                        .await
                        .map(Some);
                }
                Err(BundleRequestError::Retryable(status)) => {
                    progress.phase = FetchPhase::RetryBackoff;
                    if self.retry_after_request_failure(attempt, status).await {
                        attempt += 1;
                        continue;
                    }
                }
                Err(BundleRequestError::Terminal(error)) => {
                    progress.failure_reason = FetchFailure::TerminalRequest;
                    return Err(error);
                }
                Err(BundleRequestError::Unauthorized {
                    status_code,
                    message,
                }) => {
                    progress.phase = FetchPhase::AuthRecovery;
                    progress.failure_reason = FetchFailure::AuthRecoveryFailed;
                    match self
                        .handle_unauthorized(
                            (&mut auth, &mut auth_recovery),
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

        progress.failure_reason = FetchFailure::RequestRetryExhausted;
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

}
