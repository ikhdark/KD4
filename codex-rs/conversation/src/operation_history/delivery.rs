//! Owns the byte-bounded retry advice shown to the model.

use std::borrow::Cow;

use codex_protocol::tool_failure::ToolFailure;
use serde_json::Value;

use super::Remaining;

const PREVIOUS_ATTEMPT_LOOKUP: &str = "use the previous thread, turn and call identifiers";

const MAX_OWNER_FAILURE_BYTES: usize = 2048;

fn owner_failure_summary(owner: &serde_json::Map<String, Value>) -> Value {
    let message = owner.get("message").and_then(Value::as_str).unwrap_or_default();
    // Even if every byte needs JSON escaping, this prefix fits the envelope.
    let end = message.floor_char_boundary(message.len().min(192));
    let mut summary = serde_json::Map::from_iter([
        ("message".into(), Value::from(&message[..end])),
        ("message_truncated".into(), Value::from(end != message.len())),
        ("diagnostics_omitted".into(), Value::Bool(true)),
        ("original_record".into(), Value::from(PREVIOUS_ATTEMPT_LOOKUP)),
        ("live_operation_count".into(), Value::from(
            owner.get("live_operations").and_then(Value::as_array).map_or(0, Vec::len),
        )),
    ]);
    for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe"] {
        if let Some(value) = owner.get(key) {
            summary.insert(key.into(), value.clone());
        }
    }
    // Copy small actionable fields whole, never truncate recovery arguments.
    // An actual preflight refusal separately carries its owner's exact handles.
    for key in ["live_operations", "safe_next_actions", "field_errors"] {
        if let Some(value) = owner.get(key) {
            insert_small_field(&mut summary, key, value);
        }
    }
    Value::Object(summary)
}

pub(super) fn bounded_owner_failure(owner: &ToolFailure) -> Value {
    let full = serde_json::json!(owner);
    match full.as_object() {
        Some(fields) if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_err() => {
            owner_failure_summary(fields)
        }
        _ => full,
    }
}

fn insert_small_field(summary: &mut serde_json::Map<String, Value>, key: &str, value: &Value) {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok() {
        summary.insert(key.into(), value.clone());
        if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), &*summary).is_err() {
            summary.remove(key);
        }
    }
}

/// Bound legacy or externally acquired advisory JSON before model delivery.
pub fn retry_advice_for_delivery(advisory: &Value) -> Cow<'_, Value> {
    let Some((fields, previous, owner)) = (|| {
        let fields = advisory.as_object()?;
        let previous = fields.get("last_unsuccessful_attempt")?.as_object()?;
        let owner = previous.get("owner_failure")?.as_object()?;
        Some((fields, previous, owner))
    })() else {
        return Cow::Borrowed(advisory);
    };
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return Cow::Borrowed(advisory);
    }

    let summary = owner_failure_summary(owner);

    let mut previous_view: serde_json::Map<String, Value> = previous.iter()
        .filter(|(key, _)| key.as_str() != "owner_failure")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    previous_view.insert("owner_failure".into(), summary);
    let mut view: serde_json::Map<String, Value> = fields.iter()
        .filter(|(key, _)| key.as_str() != "last_unsuccessful_attempt")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    view.insert("last_unsuccessful_attempt".into(), Value::Object(previous_view));
    Cow::Owned(Value::Object(view))
}

pub fn annotate_failure(failure: &mut ToolFailure, advisory: &Value) {
    let details = failure.details.get_or_insert_with(|| serde_json::json!({}));
    if !details.is_object() {
        *details = serde_json::json!({"owner_details": details.take()});
    }
    details["operation_history"] = retry_advice_for_delivery(advisory).into_owned();
}
