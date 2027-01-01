//! Owns the receipt of a cell whose stored values could not be committed.

use serde_json::Value as JsonValue;

use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Rejected,
    Unknown,
}

pub(super) fn status(receipt: &JsonValue) -> Status {
    super::super::receipt_status::receipt_status(&receipt["store_commit"]).unwrap_or(Status::Unknown)
}

pub(super) fn is_store_commit_failure(receipt: &JsonValue) -> bool {
    receipt["kind"] == "code_mode_store_commit_failure" && receipt["version"].as_u64() == Some(1)
}

/// The error that ended the script itself, which the receipt of its stored values can wrap.
pub(in crate::tools::code_mode) fn script_failure(error: &str) -> std::borrow::Cow<'_, str> {
    serde_json::from_str::<JsonValue>(error).ok().filter(is_store_commit_failure)
        .and_then(|receipt| receipt["script_error"].as_str().map(str::to_owned))
        .map_or(error.into(), Into::into)
}

pub(super) fn store_commit_receipt(
    script_error: Option<&str>,
    nested_results: &[CodeModeNestedResultEvidence],
) -> Option<JsonValue> {
    // Read only the runtime's error envelope, never script-printed output.
    // Reuse the existing nested-result ledger rather than maintaining another
    // effect journal. A returned result proves observation, not rollback.
    script_error
        .and_then(|error| serde_json::from_str::<JsonValue>(error).ok())
        .filter(is_store_commit_failure)
        .map(|mut receipt| {
            receipt["automatic_replay_allowed"] = JsonValue::Bool(false);
            receipt["observed_nested_call_ids"] = serde_json::json!(
                nested_results
                    .iter()
                    .map(|result| &result.call_id)
                    .collect::<Vec<_>>()
            );
            // Retention is bounded: absent IDs are unknown, not unexecuted.
            receipt["nested_effect_inventory_complete"] = JsonValue::Bool(false);
            receipt
        })
}
