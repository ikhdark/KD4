//! Owns handing the startup prewarm over to the first sampling request.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;

use super::SessionStartupPrewarmResolution;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::TurnTimingGuard;

pub(crate) async fn claim_startup_prewarm(
    sess: &Session,
    turn_context: &TurnContext,
    preparation_timing_guard: &mut Option<TurnTimingGuard>,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    if let Some(startup_prewarm) = sess.take_session_startup_prewarm().await {
        let claim_started_at = std::time::Instant::now();
        let startup_wait = turn_context
            .turn_timing_state
            .begin_startup_prewarm_wait_outside_preparation(preparation_timing_guard);
        let resolution = startup_prewarm
            .resolve(
                &turn_context.session_telemetry,
                &sess.startup_timing,
                cancellation_token,
            )
            .await;
        drop(startup_wait);
        let timing_status = match resolution {
            SessionStartupPrewarmResolution::Cancelled => return Err(CodexErr::TurnAborted),
            SessionStartupPrewarmResolution::Settled { status, .. } => status,
        };
        turn_context.session_telemetry.record_startup_phase(
            "startup_prewarm_claim",
            claim_started_at.elapsed(),
            Some(timing_status.claim_label()),
        );
    }
    Ok(())
}
