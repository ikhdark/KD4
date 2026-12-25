//! Records which model request produced the accepted final answer.

use serde_json::Value;
use serde_json::json;

use super::LIMIT;
use super::super::*;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum FinalRequestStatus {
    NoAcceptedMessage,
    Accepted,
    Unavailable,
}

impl TurnTimingState {
    /// Bind the output at its originating completion owner, before later
    /// completion hooks/steering can accept or discard it. Never pick the last
    /// request at terminal publication as a substitute for this association.
    pub fn record_final_candidate(&self, completion: &str, item: &str) {
        let Some(identity) = self.latest_model_dispatch_identity() else { return; };
        let mut state = self.state();
        if state.measurements.final_candidates.len() < LIMIT {
            state.measurements.final_candidates.insert(completion.into(), json!({
                "completionAttemptId":completion, "itemId":item,
                "samplingRequestId":identity.sampling_request_id,
                "physicalAttemptId":identity.physical_attempt_id,
                "basis":"native_originating_completion_owner_v1"}));
        }
    }

    pub fn accepted_final_request(&self, message: Option<&codex_protocol::protocol::AcceptedFinalMessage>) -> Value {
        let Some(message) = message else { return json!({"status":FinalRequestStatus::NoAcceptedMessage}); };
        let state = self.state();
        match state.measurements.final_candidates.get(&message.completion_attempt_id)
            .filter(|row| row["itemId"].as_str() == Some(message.item_id.as_str())) {
            Some(row) => { let mut row = row.clone(); row["status"] = json!(FinalRequestStatus::Accepted); row },
            None => json!({"status":FinalRequestStatus::Unavailable, "reason":"originating_request_not_recorded"}),
        }
    }
}
