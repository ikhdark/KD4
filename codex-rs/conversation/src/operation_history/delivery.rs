//! Owns the byte-bounded retry advice shown to the model.

use std::borrow::Cow;

use codex_protocol::tool_failure::ToolFailure;
use serde::Serialize;
use serde_json::Value;

use super::Remaining;

const MAX_OWNER_FAILURE_BYTES: usize = 2048;

fn owner_failure_summary(message: &str, live_operation_count: usize) -> Value {
    // Even if every byte needs JSON escaping, this prefix fits the envelope.
    let end = message.floor_char_boundary(message.len().min(192));
    serde_json::json!({
        "message": &message[..end],
        "message_truncated": end != message.len(),
        "diagnostics_omitted": true,
        "original_record": "use the previous thread, turn and call identifiers",
        "live_operation_count": live_operation_count,
    })
}

pub(super) fn bounded_owner_failure(owner: &ToolFailure) -> Value {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), owner).is_ok() {
        return serde_json::json!(owner);
    }
    let mut summary = owner_failure_summary(&owner.message, owner.live_operations.len());
    summary["code"] = serde_json::json!(owner.code);
    summary["execution_state"] = serde_json::json!(owner.execution_state);
    summary["effects"] = serde_json::json!(owner.effects);
    summary["retry_safe"] = serde_json::json!(owner.retry_safe);
    if let Some(dispatch_state) = owner.dispatch_state {
        summary["dispatch_state"] = serde_json::json!(dispatch_state);
    }
    insert_small_field(&mut summary, "live_operations", &owner.live_operations);
    insert_small_field(&mut summary, "safe_next_actions", &owner.safe_next_actions);
    if !owner.field_errors.is_empty() {
        insert_small_field(&mut summary, "field_errors", &owner.field_errors);
    }
    summary
}

fn insert_small_field(summary: &mut Value, key: &str, value: &impl Serialize) {
    if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), value).is_ok() {
        summary[key] = serde_json::json!(value);
        if serde_json::to_writer(Remaining(MAX_OWNER_FAILURE_BYTES), &*summary).is_err() {
            summary.as_object_mut().unwrap_or_else(|| unreachable!("summary is an object")).remove(key);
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

    let message = owner.get("message").and_then(Value::as_str).unwrap_or_default();
    let live_operation_count = owner.get("live_operations")
        .and_then(Value::as_array).map_or(0, Vec::len);
    let mut summary = owner_failure_summary(message, live_operation_count);
    for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe"] {
        if let Some(value) = owner.get(key) {
            summary[key] = value.clone();
        }
    }
    // Copy small actionable fields whole, never truncate recovery arguments.
    // An actual preflight refusal separately carries its owner's exact handles.
    for key in ["live_operations", "safe_next_actions", "field_errors"] {
        if let Some(value) = owner.get(key) {
            insert_small_field(&mut summary, key, value);
        }
    }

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
