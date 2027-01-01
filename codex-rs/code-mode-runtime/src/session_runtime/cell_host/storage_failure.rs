//! Owns the cell event reported when stored values cannot be committed.

use crate::runtime::stored_value_limit_message;
use super::super::CellEvent;

const RECOVER_REJECTED_COMMIT: &str =
    "inspect retained nested call receipts; recompute only the rejected named-state transaction";
const RECOVER_UNKNOWN_COMMIT: &str =
    "inspect current named state and retained nested call receipts; durability is unconfirmed, so do not assume a rejected transaction or replay the cell";


pub(crate) fn quota_rejection(error: &str) -> String {
    storage_failure_text(Some(error), &stored_value_limit_message(), StoreCommitFailure::Rejected)
}
pub(super) fn snapshot_precommit_timeout(event: CellEvent) -> CellEvent {
    annotate_failure(event, snapshot_precommit_error)
}

pub(super) fn snapshot_precommit_error(script_error: Option<&str>) -> String {
    storage_failure_text(
        script_error,
        "snapshot commit deadline expired; no values committed",
        StoreCommitFailure::Rejected,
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
    annotate_failure(event, |script_error| storage_failure_text(script_error, &limit_error, status))
}

fn annotate_failure(mut event: CellEvent, message: impl FnOnce(Option<&str>) -> String) -> CellEvent {
    if let CellEvent::Completed { error_text, .. } = &mut event {
        *error_text = Some(message(error_text.as_deref()));
    }
    event
}

fn storage_failure_text(
    script_error: Option<&str>,
    limit_error: &str,
    status: StoreCommitFailure,
) -> String {
    let recovery = match status {
        StoreCommitFailure::Rejected => RECOVER_REJECTED_COMMIT,
        StoreCommitFailure::Unknown => RECOVER_UNKNOWN_COMMIT,
    };
    // This is a rejected local transaction, not rollback of nested
    // tools, or an uncertain durable publication of committed values.
    // Preserve the distinction across both session transports.
    serde_json::json!({
        "kind": "code_mode_store_commit_failure",
        "version": 1,
        "store_commit": status,
        "message": limit_error,
        "script_error": script_error,
        "external_effects_rolled_back": false,
        "automatic_replay_allowed": false,
        "recovery": recovery,
    }).to_string()
}
