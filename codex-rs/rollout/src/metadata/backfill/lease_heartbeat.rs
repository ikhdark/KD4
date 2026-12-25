//! Owns keeping a claimed backfill lease alive during its pass.

use tracing::warn;

use crate::metadata::read_stop::BackfillReadStop;

/// Scoped to one claimed pass. A heartbeat owns no watermark and cannot
/// resurrect a released or superseded claim.
pub(in crate::metadata) struct BackfillHeartbeat(tokio::task::JoinHandle<()>);

impl BackfillHeartbeat {
    pub(super) fn start(
        runtime: codex_state::StateRuntime,
        claim: codex_state::BackfillClaim,
        lease_seconds: i64,
        stop: BackfillReadStop,
    ) -> Self {
        let cadence = std::time::Duration::from_secs(lease_seconds.max(1) as u64) / 3;
        Self(tokio::spawn(async move {
            loop {
                tokio::time::sleep(cadence).await;
                if stop.requested() {
                    return;
                }
                if let Err(error) = runtime.renew_backfill_claim(&claim).await {
                    if !stop.requested() {
                        warn!(target: crate::metadata::LOG_TARGET, %error, "failed to renew rollout backfill claim; abandoning the pass");
                        stop.abandon();
                    }
                    return;
                }
            }
        }))
    }
}

impl Drop for BackfillHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}
