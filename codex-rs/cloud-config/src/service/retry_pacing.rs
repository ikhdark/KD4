//! Owns the wait between bundle request attempts.

use std::time::Duration;

use codex_http_client::capped_backoff;
use codex_http_client::paced_retry_deadline;

use crate::backend::RetryableFailureKind;
use super::CloudConfigBundleService;

pub(super) const CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS: usize = 5;

// Keep this service's retry policy without depending on the core agent harness.
pub(super) fn backoff(attempt: u64) -> Duration {
    capped_backoff(
        Duration::from_millis(200),
        attempt.max(1),
        Duration::from_secs(30),
    )
}

impl CloudConfigBundleService {
    pub(super) async fn retry_after_request_failure(
        &self,
        attempt: usize,
        status: RetryableFailureKind,
    ) -> bool {
        if attempt < CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS {
            tracing::warn!(
                target: super::LOG_TARGET, status = ?status,
                attempt,
                max_attempts = CLOUD_CONFIG_BUNDLE_MAX_ATTEMPTS,
                "Failed to fetch cloud config bundle; retrying"
            );
            let deadline = paced_retry_deadline(
                tokio::time::Instant::now(),
                backoff(attempt as u64),
                status.retry_after().map(codex_http_client::RetryAfter::deadline),
                None,
            );
            // The enclosing startup deadline remains authoritative. Advice
            // beyond it exhausts that budget instead of causing an early retry.
            tokio::time::sleep_until(deadline).await;
            true
        } else {
            false
        }
    }
}
