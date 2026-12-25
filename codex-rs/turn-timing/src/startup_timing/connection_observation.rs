//! Observes who claimed or released a prewarmed connection.

use std::sync::Arc;

use super::StartupTimingState;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ReleaseFacts {
    pub cause: &'static str,
    pub age_ms: Option<u64>,
    pub idle_ms: Option<u64>,
    pub observed_responses: Option<u64>,
}

/// Travels with the actual transport, including transfer into the ordinary turn/cache.
/// Release observes ownership, not a server close or proof the socket was still healthy.
#[derive(Debug)]
pub struct StartupConnectionObservation {
    pub(super) timing: Arc<StartupTimingState>,
    pub(super) connection_id: String,
    pub(super) owner_id: String,
    pub(super) release_reason: &'static str,
    pub(super) release: Option<ReleaseFacts>,
}

impl StartupConnectionObservation {
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn claimed(&self) {
        self.timing.record_lifecycle(
            "connection_claimed", Some(&self.connection_id), Some(&self.owner_id),
            Some("adopted_by_ordinary_turn"), None,
        );
    }

    pub fn release_with_facts(mut self, reason: &'static str, facts: ReleaseFacts) {
        self.release = Some(facts);
        self.release(reason);
    }

    pub fn release(mut self, reason: &'static str) {
        self.release_reason = reason;
    }
}

impl Drop for StartupConnectionObservation {
    fn drop(&mut self) {
        self.timing.record_lifecycle(
            "connection_released", Some(&self.connection_id), Some(&self.owner_id),
            Some(self.release_reason), self.release,
        );
    }
}
