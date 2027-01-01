use serde_json::Value as JsonValue;

/// Returns the small control-plane subset that must survive model projection
/// and wrapper conversion. Payload arrays and text remain spillable unless the
/// producer gives them one of these explicit semantic identities.
pub fn essential_projection_fields(value: &JsonValue) -> JsonValue {
    // Producer-owned metadata is merged separately. Bound both the bytes we
    // retain and the nodes we inspect; discarded payload spends only work.
    let mut budget = ControlProjectionBudget {
        bytes: 8192,
        work: 8192,
    };
    essential_projection_fields_bounded(value, 0, &mut budget)
}

const CONTROL_VALUE_MAX_BYTES: usize = 2048;
// A single wide payload cannot monopolize traversal of its sibling envelopes.
const CONTROL_PROJECTION_MAX_OBJECT_FIELDS: usize = 1024;

struct ControlProjectionBudget {
    bytes: usize,
    work: usize,
}

impl ControlProjectionBudget {
    fn visit(&mut self) -> bool {
        if self.work == 0 || self.bytes < 2 {
            return false;
        }
        self.work -= 1;
        true
    }
}

fn charge_control_bytes(remaining: &mut usize, bytes: usize) -> Option<()> {
    *remaining = remaining.checked_sub(bytes)?;
    Some(())
}

fn control_json_string_bytes(text: &str, limit: usize) -> Option<usize> {
    if text.len().saturating_add(2) > limit {
        return None;
    }
    let mut bytes = text.len() + 2;
    for byte in text.bytes() {
        bytes += codex_utils_string::json_escape_extra_bytes(byte);
        if bytes > limit {
            return None;
        }
    }
    Some(bytes)
}

fn charge_small_control_value(value: &JsonValue, depth: usize, remaining: &mut usize) -> Option<()> {
    if depth > 4 {
        return None;
    }
    match value {
        JsonValue::String(text) => {
            let bytes = control_json_string_bytes(text, *remaining)?;
            charge_control_bytes(remaining, bytes)
        }
        JsonValue::Array(values) if values.len() <= 16 => {
            charge_control_bytes(remaining, 2 + values.len().saturating_sub(1))?;
            for value in values {
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Object(fields) if fields.len() <= 16 => {
            charge_control_bytes(remaining, 2 + fields.len().saturating_sub(1))?;
            for (key, value) in fields {
                charge_control_bytes(remaining, 1)?;
                let bytes = control_json_string_bytes(key, *remaining)?;
                charge_control_bytes(remaining, bytes)?;
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Array(_) | JsonValue::Object(_) => None,
        JsonValue::Null | JsonValue::Bool(true) => charge_control_bytes(remaining, 4),
        JsonValue::Bool(false) => charge_control_bytes(remaining, 5),
        JsonValue::Number(number) => charge_control_bytes(remaining, number.as_str().len()),
    }
}

fn insert_projected_control(
    projected: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    value: &JsonValue,
    essential: bool,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) {
    // Reserve a colon and a separator (even for the first retained field).
    let Some(key_bytes) = control_json_string_bytes(key, budget.bytes.saturating_sub(2)) else {
        return;
    };
    let available = budget.bytes - key_bytes - 2;
    if essential {
        let limit = CONTROL_VALUE_MAX_BYTES.min(available);
        let mut remaining = limit;
        if charge_small_control_value(value, 0, &mut remaining).is_some() {
            budget.bytes = available - (limit - remaining);
            projected.insert(key.to_owned(), value.clone());
            return;
        }
    }
    if !value.is_object() && !value.is_array() {
        return;
    }
    let before = budget.bytes;
    budget.bytes = available;
    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
    if is_empty_projection(&nested) {
        budget.bytes = before;
    } else {
        projected.insert(key.to_owned(), nested);
    }
}

// List rows carry externally tagged lifecycle states. Keep the name and
// discriminant together: a terminal report must not spend the rest of the
// list's control budget. The complete report stays in the canonical result.
fn listed_agent(
    row: &serde_json::Map<String, JsonValue>,
    budget: &mut ControlProjectionBudget,
) -> Option<JsonValue> {
    // The list leaves out an absent task message.
    let fields = 3 + usize::from(row.contains_key("last_task_message"));
    if row.len() != fields || !row.get("runtime_loaded")?.is_boolean() {
        return None;
    }
    let name = row.get("agent_name")?.as_str()?;
    let (tag, cause) = match row.get("agent_status")? {
        JsonValue::String(status) => (status.as_str(), None),
        JsonValue::Object(status) if status.len() == 1 => {
            let (tag, body) = status.iter().next()?;
            (tag.as_str(), body.get("stop_cause").and_then(JsonValue::as_str))
        }
        _ => return None,
    };
    if name.len() + tag.len() + cause.map_or(0, str::len) > budget.bytes {
        return Some(JsonValue::Null);
    }
    let mut state = serde_json::json!({"agent_name": name, "agent_status": tag});
    if let Some(cause) = cause {
        state["stop_cause"] = cause.into();
    }
    let mut remaining = budget.bytes;
    if charge_small_control_value(&state, 0, &mut remaining).is_none() {
        return Some(JsonValue::Null);
    }
    budget.bytes = remaining;
    Some(state)
}

fn essential_projection_fields_bounded(
    value: &JsonValue,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) -> JsonValue {
    if !budget.visit() || depth > 16 {
        return JsonValue::Null;
    }
    match value {
        JsonValue::Object(object) => {
            if let Some(agent) = listed_agent(object, budget) {
                return agent;
            }
            let before = budget.bytes;
            budget.bytes -= 2;
            let mut projected = serde_json::Map::new();
            // Give native continuation spellings the first claim on the
            // work and byte budgets, regardless of their position.
            if object.len() > CONTROL_PROJECTION_MAX_OBJECT_FIELDS {
                for &key in PRIORITY_CONTINUATION_IDS
                    .iter()
                    .chain(CURSOR_CONTROL_KEYS)
                    .chain(ESSENTIAL_CONTROL_KEYS)
                {
                    if !budget.visit() {
                        break;
                    }
                    if let Some(value) = object.get(key) {
                        insert_projected_control(&mut projected, key, value, true, depth, budget);
                    }
                }
            }
            let mut ordinary = Vec::new();
            for (key, value) in object.iter().take(CONTROL_PROJECTION_MAX_OBJECT_FIELDS) {
                if !budget.visit() {
                    break;
                }
                if is_essential_key(key) {
                    if !projected.contains_key(key) {
                        insert_projected_control(&mut projected, key, value, true, depth, budget);
                    }
                } else if key != "structuredContent" && (value.is_object() || value.is_array()) {
                    ordinary.push((key, value));
                }
            }
            if let Some(structured) = object.get("structuredContent") {
                insert_projected_control(
                    &mut projected, "structuredContent", structured, false, depth, budget,
                );
            }
            for (key, value) in ordinary {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                insert_projected_control(&mut projected, key, value, false, depth, budget);
            }
            if projected.is_empty() {
                budget.bytes = before;
            }
            JsonValue::Object(projected)
        }
        JsonValue::Array(values) => {
            // Null placeholders retain source indexes. Reserve their space
            // before walking children and refund it when the array is omitted.
            let before = budget.bytes;
            let placeholders = values.len().saturating_mul(5).saturating_add(2);
            if placeholders > budget.bytes {
                return JsonValue::Null;
            }
            budget.bytes -= placeholders;
            let mut projected = Vec::new();
            for (index, value) in values.iter().enumerate() {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                if value.is_object() || value.is_array() {
                    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
                    if !is_empty_projection(&nested) {
                        projected.resize(index, JsonValue::Null);
                        projected.push(nested);
                    }
                } else {
                    budget.work -= 1;
                }
            }
            if projected.is_empty() {
                budget.bytes = before;
                JsonValue::Null
            } else {
                projected.resize(values.len(), JsonValue::Null);
                JsonValue::Array(projected)
            }
        }
        _ => JsonValue::Null,
    }
}

pub(super) fn merge_projection_values(target: &mut JsonValue, incoming: JsonValue) {
    match (target, incoming) {
        (JsonValue::Object(target), JsonValue::Object(incoming)) => {
            for (key, value) in incoming {
                match target.get_mut(&key) {
                    Some(existing) => merge_projection_values(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (JsonValue::Array(target), JsonValue::Array(incoming)) => {
            let shared = target.len().min(incoming.len());
            let mut incoming = incoming.into_iter();
            for (existing, value) in target.iter_mut().take(shared).zip(incoming.by_ref()) {
                merge_projection_values(existing, value);
            }
            target.extend(incoming);
        }
        (target, incoming) if is_empty_projection(target) => *target = incoming,
        _ => {}
    }
}

fn is_empty_projection(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Null)
        || matches!(value, JsonValue::Object(object) if object.is_empty())
        || matches!(value, JsonValue::Array(values) if values.is_empty())
}

// Arbitrary identifier spellings are best-effort within the general scan.
const PRIORITY_CONTINUATION_IDS: &[&str] = &[
    "id",
    "session_id",
    "sessionId",
    "process_id",
    "processId",
    "artifact_id",
    "artifactId",
];

const CURSOR_CONTROL_KEYS: &[&str] = &[
    "cursor",
    "nextCursor",
    "next_cursor",
    "nextcursor",
    "nextCursors",
    "next_cursors",
    "nextcursors",
    "previousCursor",
    "previous_cursor",
    "previouscursor",
];

const ESSENTIAL_CONTROL_KEYS: &[&str] = &[
    "abort_reason",
    "aborted",
    "abortreason",
    "action",
    "agent_status",
    "attempt_state",
    "complete",
    "effective_walk_options",
    "error",
    "failure_signature",
    "gates",
    "lease_state",
    "limits_clamped",
    "next_action",
    "next_required_action",
    "nextrequiredaction",
    "omitted_count",
    "omitted_error_count",
    "omitted_item_counts",
    "omitted_result_count",
    "omittedcount",
    "omittederrorcount",
    "omittedresultcount",
    "outcome",
    "pending_gates",
    "previous_status",
    "raw_output_artifact_retention_limit_hit",
    "raw_output_artifact_retention_limit_reason",
    "remaining_count",
    "remaining_match_count",
    "remaining_result_count",
    "remainingcount",
    "remainingmatchcount",
    "remainingresultcount",
    "search_complete",
    "state",
    "state_revision",
    "status",
    "truncated",
    "truncated_count",
    "truncatedcount",
    "unchanged",
    "unresolved_gates",
];

fn is_essential_key(key: &str) -> bool {
    key == "id"
        || key.ends_with("_id")
        || key.ends_with("Id")
        || CURSOR_CONTROL_KEYS
            .iter()
            .chain(ESSENTIAL_CONTROL_KEYS)
            .any(|candidate| key.eq_ignore_ascii_case(candidate))
}
