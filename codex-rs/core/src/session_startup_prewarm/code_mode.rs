//! Owns warming the Code Mode host in the background.

use std::sync::Arc;
use std::time::Instant;

use tracing::warn;

use crate::session::session::Session;
use crate::startup_timing::PrewarmStatus;

const CODE_MODE_PREWARM_PHASE: &str = "code_mode_prewarm";

impl Session {
    /// Warms the code-mode host in the background so the first cell of the
    /// first turn does not wait for isolate and host startup. This is
    /// independent of tool-router and model prewarm above.
    pub(crate) fn schedule_code_mode_prewarm(self: &Arc<Self>) {
        // An unavailable or prohibited host is reported once by the turn
        // warning; starting it here could only fail or bypass the prohibition.
        if !self.services.code_mode_service.is_available() {
            return;
        }
        let session = Arc::clone(self);
        tokio::spawn(async move {
            let started_at = Instant::now();
            let result = tokio::select! {
                biased;
                _ = session.startup_cancellation.cancelled() => return,
                result = session.services.code_mode_service.prewarm() => result,
            };
            let status = if result.is_ok() { PrewarmStatus::Ready } else { PrewarmStatus::Failed };
            session.services.session_telemetry.record_startup_phase(
                CODE_MODE_PREWARM_PHASE,
                started_at.elapsed(),
                Some(status.as_str()),
            );
            if let Err(error) = result {
                warn!(target: super::LOG_TARGET, %error, "code-mode host prewarm failed; the first cell will retry startup");
            }
        });
    }
}
