//! Owns which repeated failure facts a displayed result omits.

use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use serde_json::Value;

// Accept only string tags, not serde's alternate object encoding for enums.
fn status_is<'a, T: serde::Deserialize<'a> + PartialEq>(value: &'a Value, expected: T) -> bool {
    value.is_string() && T::deserialize(value).is_ok_and(|actual| actual == expected)
}

pub(super) fn failure_without_effects(raw: &Value) -> bool {
    let failure = &raw["tool_failure"];
    status_is(&failure["execution_state"], ToolExecutionState::NotStarted)
        && status_is(&failure["effects"], ToolEffectsState::None)
}

pub(super) fn compact_failed_action_echoes(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    if !failure_without_effects(raw) {
        return;
    }
    let actions = raw["tool_failure"]["safe_next_actions"].as_array();
    if let Some(actions) = actions
        && printed.get("tool_failure").and_then(|failure| failure["safe_next_actions"].as_array()) == Some(actions)
        && let Some(errors) = printed
            .get_mut("tool_failure")
            .and_then(|failure| failure.get_mut("field_errors"))
            .and_then(Value::as_array_mut)
    {
        for error in errors.iter_mut().filter_map(Value::as_object_mut) {
            let Some(correction) = error.get("correction").and_then(Value::as_str) else {
                continue;
            };
            if let Some(index) = actions.iter().position(|action| action.as_str() == Some(correction)) {
                let reference = Value::from(format!("tool_failure.safe_next_actions[{index}]"));
                if correction.len() > reference.to_string().len() + 8 {
                    error.shift_remove("correction");
                    error.insert("correction_same_as".into(), reference);
                }
            }
        }
    }
}
