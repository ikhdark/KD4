//! Owns how a pass that read rollouts gives back or completes its claim.

use tracing::info;
use tracing::warn;

use super::BackfillPass;
use super::lease_heartbeat::BackfillHeartbeat;
use super::progress::PassProgress;

pub(super) async fn end_claim(
    pass: BackfillPass<'_>,
    heartbeat: BackfillHeartbeat,
    progress: &mut PassProgress,
) {
    let BackfillPass { runtime, codex_home, claim, limit } = pass;
    // Dropped queue entries may still own a blocking scan. Stop those before
    // handing back the claim or awaiting final metric emission.
    limit.read_stop.abandon();
    drop(heartbeat);
    if progress.unresolved_failures || progress.stopped {
        // Source version/fence races need retry, but aren't evidence that the
        // earlier certificate became invalid. Verified gaps withdrew it above.
        if progress.stopped {
            info!(target: crate::metadata::LOG_TARGET,
                "state db backfill paused at {}; a later worker resumes from its checkpoint",
                codex_home.display()
            );
        }
        if let Err(err) = runtime.release_backfill_claim(claim).await {
            warn!(target: crate::metadata::LOG_TARGET,
                "failed to release incomplete backfill at {}: {err}",
                codex_home.display()
            );
        }
    } else if let Err(err) = runtime
        .complete_backfill_claim(claim, progress.contiguous_watermark.as_deref())
        .await
    {
        progress.unresolved_failures = true;
        warn!(target: crate::metadata::LOG_TARGET,
            "failed to mark backfill complete at {}: {err}",
            codex_home.display()
        );
        if let Err(pending_err) = runtime.release_backfill_claim(claim).await {
            warn!(target: crate::metadata::LOG_TARGET,
                "failed to release backfill after completion error at {}: {pending_err}",
                codex_home.display()
            );
        }
    }
}
