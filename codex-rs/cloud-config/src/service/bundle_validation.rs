//! Owns off-thread validation of a fetched bundle.

use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use tokio::sync::Semaphore;

use crate::metrics::FetchFailure;
use crate::metrics::FetchPhase;
use crate::metrics::FetchProgress;
use crate::validation::validate_bundle;
use super::CloudConfigBundleService;

// A blocking validation that has already started cannot be cancelled. Keep its
// permit until the worker exits, including after the startup observer times out.
static BUNDLE_VALIDATION_SLOTS: Semaphore = Semaphore::const_new(2);

impl CloudConfigBundleService {
    pub(super) async fn validate_remote_bundle(
        &self,
        deadline: tokio::time::Instant,
        progress: &mut FetchProgress,
        bundle: CloudConfigBundle,
    ) -> Result<CloudConfigBundle, CloudConfigBundleLoadError> {
        progress.phase = FetchPhase::Validation;
        self.validate_current()?;
        let permit = BUNDLE_VALIDATION_SLOTS
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!("the process-wide validation semaphore is never closed"));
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
            progress.failure_reason = FetchFailure::ValidationWorkerFailed;
            CloudConfigBundleLoadError::new(
                CloudConfigBundleLoadErrorCode::Internal,
                None,
                format!("cloud config bundle validation task failed: {err}"),
            )
        })?;
        let bundle = validated.inspect_err(|error: &CloudConfigBundleLoadError| {
            if error.code() == CloudConfigBundleLoadErrorCode::InvalidBundle {
                progress.failure_reason = FetchFailure::InvalidBundle;
            }
        })?;

        progress.phase = FetchPhase::Publication;
        // Keep the exact auth fence, and never admit a late validation result.
        // The loader fences publication separately.
        self.publish_if_current(|| {
            self.check_deadline(deadline)?;
            Ok(bundle)
        })?
    }
}
