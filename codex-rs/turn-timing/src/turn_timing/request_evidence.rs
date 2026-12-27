//! What a request that shares no turn clock can say about itself.

use codex_protocol::protocol::TurnTimingModelRequest;
use serde::Serialize;

use super::TurnTimingState;

/// How the last provider attempt of a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestOutcome {
    NeverSent,
    /// It was sent, and no usage receipt arrived.
    NoReceipt,
    Metered,
}

#[derive(Debug, Serialize)]
pub struct RequestEvidence {
    pub outcome: RequestOutcome,
    /// Origin of every offset in `request`, in the named process clock and in
    /// wall time.
    pub clock_domain_id: Option<String>,
    pub started_at_ns: u64,
    pub started_at_unix_ms: Option<i64>,
    pub request: TurnTimingModelRequest,
}

impl TurnTimingState {
    /// The retained requests as they stand now. Later receipts still settle.
    pub fn request_evidence(&self) -> Vec<RequestEvidence> {
        let state = self.state();
        let mut saturation_count = 0;
        state.model_requests.iter().map(|request| {
            let request = request.protocol_model_request(&mut saturation_count);
            let outcome = if request.dispatch_ms.is_none() {
                RequestOutcome::NeverSent
            } else if request.physical_attempt_ids.last()
                .is_some_and(|attempt| request.token_usage_by_attempt.contains_key(attempt))
            {
                RequestOutcome::Metered
            } else {
                RequestOutcome::NoReceipt
            };
            RequestEvidence {
                outcome,
                clock_domain_id: state.activity_timeline.clock_domain_id.clone(),
                started_at_ns: state.activity_timeline.started_at_ns,
                started_at_unix_ms: state.started_sample.map(|sample| sample.time.wall_unix_ms),
                request,
            }
        }).collect()
    }
}
