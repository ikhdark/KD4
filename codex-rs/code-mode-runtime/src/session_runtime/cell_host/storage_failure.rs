//! Owns the cell event reported when stored values cannot be committed.

use crate::runtime::stored_value_limit_message;
use super::super::CellEvent;

const RECOVER_REJECTED_COMMIT: &str =
    "inspect retained nested call receipts; recompute only the rejected named-state transaction";
const RECOVER_UNKNOWN_COMMIT: &str =
    "inspect current named state and retained nested call receipts; durability is unconfirmed, so do not assume a rejected transaction or replay the cell";

pub(super) fn snapshot_precommit_timeout(event: CellEvent) -> CellEvent {
    storage_failure_event(
        event,
        "snapshot commit deadline expired; no values committed".into(),
    )
}

pub(super) fn storage_rejected_event(event: CellEvent) -> CellEvent {
    storage_failure_event(event, stored_value_limit_message())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StoreCommitFailure {
    Rejected,
    Unknown,
}

pub(super) fn storage_failure_event(event: CellEvent, limit_error: String) -> CellEvent {
    storage_failure_event_with_status(event, limit_error, StoreCommitFailure::Rejected)
}

pub(super) fn storage_failure_event_with_status(
    event: CellEvent,
    limit_error: String,
    status: StoreCommitFailure,
) -> CellEvent {
    match event {
        CellEvent::Completed {
            content_items,
            error_text,
            output_loss,
        } => {
            let recovery = match status {
                StoreCommitFailure::Rejected =>
                    RECOVER_REJECTED_COMMIT,
                StoreCommitFailure::Unknown =>
                    RECOVER_UNKNOWN_COMMIT,
            };
            // This is a rejected local transaction, not rollback of nested
            // tools, or an uncertain durable publication of committed values.
            // Preserve the distinction across both session transports.
            let error_text = Some(serde_json::json!({
                "kind": "code_mode_store_commit_failure",
                "version": 1,
                "store_commit": status,
                "message": limit_error,
                "script_error": error_text,
                "external_effects_rolled_back": false,
                "automatic_replay_allowed": false,
                "recovery": recovery,
            }).to_string());
            CellEvent::Completed {
                content_items,
                error_text,
                output_loss,
            }
        }
        event => event,
    }
}
