//! Logs the duration of coarse startup phases.

use std::time::Instant;

/// Debug timeline of one startup-path operation: `RUST_LOG=codex_startup_phase=debug`.
pub struct StartupPhaseLog {
    scope: &'static str,
    last: Instant,
}

impl StartupPhaseLog {
    pub fn start(scope: &'static str) -> Self {
        Self {
            scope,
            last: Instant::now(),
        }
    }

    /// Records the time since the previous mark as `phase`.
    pub fn mark(&mut self, phase: &'static str) {
        let now = Instant::now();
        tracing::debug!(
            target: "codex_startup_phase",
            scope = self.scope,
            phase,
            elapsed_us = now.duration_since(self.last).as_micros() as u64,
        );
        self.last = now;
    }

    /// Times one branch of a parallel join without moving the sequential mark.
    pub async fn observe_branch<F: std::future::Future>(
        &self,
        branch: &'static str,
        future: F,
    ) -> F::Output {
        let started = tracing::enabled!(target: "codex_startup_phase", tracing::Level::DEBUG)
            .then(Instant::now);
        let result = future.await;
        if let Some(started) = started {
            tracing::debug!(
                target: "codex_startup_phase",
                scope = self.scope,
                branch,
                elapsed_us = started.elapsed().as_micros() as u64,
            );
        }
        result
    }
}
