//! Owns the receipt for wake pages drained without a model turn.

use codex_agent_task_store::MAX_WAKE_EVENTS_PER_READ;
use codex_agent_task_store::MAX_WAKE_EVENTS_PER_ROOT;
use sha2::Digest;
use sha2::Sha256;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use serde_json::json;
use super::result::WaitAgentResult;

pub(super) const MAX_WAKE_EVENT_DRAIN_PAGES: usize =
    MAX_WAKE_EVENTS_PER_ROOT.div_ceil(MAX_WAKE_EVENTS_PER_READ);

pub(super) fn sha256_text(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub(super) fn continuation_receipt(
    root_session_id: &Option<String>,
    consuming_agent_path: &String,
    drained_event_pages: u32,
    result: &mut WaitAgentResult,
) {
    if drained_event_pages > 0 {
        let resource_identity_hash = sha256_text(&format!(
            "agent-event-wait\0{}\0{}",
            root_session_id.as_deref().unwrap_or_default(),
            *consuming_agent_path,
        ));
        let state_revision = sha256_text(
            &json!({
                "cursor": &result.cursor,
                "typed_deltas": &result.typed_deltas,
                "truncated_count": result.truncated_count,
                "nudged_assignment_ids": &result.nudged_assignment_ids,
                "timed_out": result.timed_out,
            })
            .to_string(),
        );
        result.deterministic_continuation_receipts.push(
            TurnTimingDeterministicContinuationReceipt {
                class: DeterministicContinuationClass::AgentEventWait,
                wire_identity: String::new(),
                resource_identity_hash,
                state_revision,
                host_action: DeterministicContinuationHostAction::AwaitStateChange,
                action_bounds_hash: sha256_text(
                    &json!({
                        "cursor": &result.cursor,
                        "internally_drained_event_pages": drained_event_pages,
                        "max_event_pages": MAX_WAKE_EVENT_DRAIN_PAGES,
                        "max_events": MAX_WAKE_EVENTS_PER_ROOT,
                        "termination": "backlog-exhausted-or-revision-change-or-input-or-terminal-or-error-or-aggregate-bound-or-cancellation",
                    })
                    .to_string(),
                ),
                suppressed_continuation_count: drained_event_pages,
            },
        );
    }
}
