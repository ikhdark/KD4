//! Owns the retry advice a model reads: the part of a call's record it can act on.

use codex_protocol::tool_failure::ToolFailure;
use serde_json::Map;
use serde_json::Value;

use super::Remaining;

const MAX_OWNER_FAILURE_BYTES: usize = 2048;
const OVERSIZED_MESSAGE_BYTES: usize = 192;

/// An earlier failure in the size a later call can carry along. Its details stay with the
/// earlier call's own result.
pub(super) fn bounded_owner_failure(owner: &ToolFailure) -> Value {
    let owner = ToolFailure { details: None, ..owner.clone() };
    let full = serde_json::json!(owner);
    if fits(&full) {
        return full;
    }
    // Even if every byte needs JSON escaping, this prefix fits.
    let end = owner.message.floor_char_boundary(owner.message.len().min(OVERSIZED_MESSAGE_BYTES));
    let mut summary = serde_json::json!({
        "message": &owner.message[..end],
        "message_truncated": end != owner.message.len(),
        "live_operation_count": owner.live_operations.len(),
    });
    // The rest is copied whole or not at all: a cut recovery argument would mislead.
    for key in [
        "code", "execution_state", "dispatch_state", "effects", "retry_safe",
        "live_operations", "safe_next_actions", "field_errors",
    ] {
        if let Some(value) = full.get(key) {
            summary[key] = value.clone();
            if !fits(&summary)
                && let Some(fields) = summary.as_object_mut()
            {
                fields.shift_remove(key);
            }
        }
    }
    summary
}

fn fits(value: &Value) -> bool {
    serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok()
}

/// Nothing when the same input has not failed in this state and no earlier attempt waits for
/// recovery: a failure before an edit says nothing about the result after it.
pub fn retry_advice(record: &Value) -> Option<Value> {
    let recovery_required = record["recovery_required"] == true;
    if record["unchanged_unsuccessful_attempt_count"].as_u64().unwrap_or(0) == 0 && !recovery_required {
        return None;
    }
    let mut advice = present_fields(
        record, &["unchanged_unsuccessful_attempt_count", "previous_unsuccessful_attempt_count"],
    );
    if recovery_required {
        advice.insert("recovery_required".into(), true.into());
    }
    advice.insert(
        "last_unsuccessful_attempt".into(),
        present_fields(
            &record["last_unsuccessful_attempt"], &["call_id", "outcome", "owner_failure", "owner_resolution"],
        )
        .into(),
    );
    Some(advice.into())
}

fn present_fields(source: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), source.get(*key).filter(|value| !value.is_null())?.clone())))
        .collect()
}

pub fn annotate_failure(failure: &mut ToolFailure, record: &Value) {
    let Some(advice) = retry_advice(record) else { return };
    let details = failure.details.get_or_insert_with(|| serde_json::json!({}));
    if !details.is_object() {
        *details = serde_json::json!({"owner_details": details.take()});
    }
    details["operation_history"] = advice;
}
