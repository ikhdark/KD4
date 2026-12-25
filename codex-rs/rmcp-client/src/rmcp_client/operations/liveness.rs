//! Owns the evidence that an MCP session is still alive.

use std::time::Duration;

use tokio::sync::watch;

/// Upper bound for the liveness ping that gates a call after a timeout.
pub(super) const LIVENESS_PROBE_MAX: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(super) enum LivenessProbeOutcome {
    Responsive,
    TimedOut,
    Failed,
}

type LivenessObservation = watch::Receiver<Option<LivenessProbeOutcome>>;

// This state belongs to one physical session, not to its replaceable client.
// Keep old completions and timeout observations from touching a new session.
#[derive(Default)]
pub(crate) struct SessionLiveness {
    pub(super) epoch: u64,
    pub(super) suspect: bool,
    pub(super) probe: Option<LivenessObservation>,
}

impl SessionLiveness {
    pub(super) fn mark_timeout(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.suspect = true;
        self.probe = None;
    }
}
