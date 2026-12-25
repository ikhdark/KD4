//! Owns the warning for a slow artifact commit phase.

use std::path::Path;

// A commit phase at least this long is logged with its name, so a held tool
// result can be attributed to admission, the shared lock, or bookkeeping.
const SLOW_ARTIFACT_COMMIT_PHASE: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) fn record_slow_artifact_commit_phase(root: &Path, phase: &'static str, started: std::time::Instant) {
    let elapsed = started.elapsed();
    if elapsed >= SLOW_ARTIFACT_COMMIT_PHASE {
        tracing::warn!(target: "codex_retention_pressure",
            root = %root.display(),
            phase,
            elapsed_ms = %elapsed.as_millis(),
            "a canonical artifact commit phase was slow; tool results wait for their artifact"
        );
    }
}
