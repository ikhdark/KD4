//! Owns which repeated failure facts a displayed result omits.

use codex_protocol::operation_history;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::Value;

/// The command rejection of saved sessions. Nothing writes the metadata line any more.
const EARLIER_ERROR_METADATA: &str = "\nTool error metadata: ";
const EARLIER_REJECTION_REASON: &str = "\nReason: ";
const EARLIER_REJECTION_USE: &str = "\nUse: ";

/// Apply the same display-only retry-memory rule to an uncaught native error.
/// The bridge's Error message/property and original tool receipt stay intact.
pub fn model_visible_error_text(text: &str) -> Option<String> {
    let (line, tail) = text.split_once('\n').map_or((text, None), |(line, tail)| (line, Some(tail)));
    let mut envelope: Value = serde_json::from_str(line.strip_prefix("Error: ")?).ok()?;
    let object = envelope.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    serde_json::from_value::<codex_protocol::tool_failure::ToolFailure>(
        object.get("tool_failure")?.clone(),
    ).ok()?;
    if !omit_first_failure_history(object) {
        return None;
    }
    let mut projected = format!("Error: {envelope}");
    if let Some(tail) = tail {
        projected.push('\n');
        projected.push_str(tail);
    }
    Some(projected)
}

/// Reuse the display rule on an already-decoded, owned native failure envelope.
pub fn omit_first_failure_history(projected: &mut serde_json::Map<String, Value>) -> bool {
    let Some(failure) = projected.get_mut("tool_failure") else { return false };
    let repeated_reason = omit_repeated_powershell_reason(failure);
    // Selector summaries link to the full diagnostic; they do not duplicate it.
    let history = failure.get_mut("details").and_then(Value::as_object_mut)
        .is_some_and(omit_first_attempt_history);
    history || repeated_reason
}

// Accept only string tags, not serde's alternate object encoding for enums.
fn status_is<'a, T: serde::Deserialize<'a> + PartialEq>(value: &'a Value, expected: T) -> bool {
    value.is_string() && T::deserialize(value).is_ok_and(|actual| actual == expected)
}

pub(super) fn failure_without_effects(raw: &Value) -> bool {
    let failure = &raw["tool_failure"];
    status_is(&failure["execution_state"], ToolExecutionState::NotStarted)
        && status_is(&failure["effects"], ToolEffectsState::None)
}

fn omit_repeated_powershell_reason(failure: &mut Value) -> bool {
    if !status_is(&failure["code"], ToolFailureCode::InvalidSyntax)
        || failure["details"]["handler_refusal"] != "powershell_syntax"
    {
        return false;
    }
    let Some(message) = failure["message"].as_str() else { return false };
    let Some((reason, metadata)) = message.rsplit_once(EARLIER_ERROR_METADATA) else { return false };
    let (metadata, suffix) = metadata.split_once('\n').unwrap_or((metadata, ""));
    let Ok(Value::Object(metadata)) = serde_json::from_str(metadata) else { return false };
    if metadata.len() != 2 || metadata["kind"] != "powershell_syntax"
        || !metadata["summary"].as_str().is_some_and(|summary| {
            !summary.is_empty()
                && reason.split_once(EARLIER_REJECTION_REASON).is_some_and(|(_, detail)| {
                    detail == summary || detail.strip_prefix(summary)
                        .is_some_and(|rest| rest.starts_with(EARLIER_REJECTION_USE))
                })
        })
    {
        return false;
    }
    failure["message"] = Value::String(if suffix.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}\n{suffix}")
    });
    true
}

/// The policy of saved sessions. Nothing writes it any more.
const EARLIER_RETRY_POLICY: &str = "memory_is_not_authorization_or_a_permanent_retry_ban; unchanged_uncertain_attempts_require_owner_recovery_first; changed_state_or_settled_no_effects_transient_failures_allow_reconsideration";

/// Retry memory exists to surface earlier outcomes for identical input. A
/// first attempt has none, so its advisory repeats only this call's identity
/// and fixed policy text. Scripts and harness fingerprints keep the native field.
pub fn omit_first_attempt_history(projected: &mut serde_json::Map<String, Value>) -> bool {
    first_attempt_history_is_redundant(projected)
        && projected.shift_remove("operation_history").is_some()
}

pub(super) fn first_attempt_history_is_redundant(object: &serde_json::Map<String, Value>) -> bool {
    let Some(history) = object.get("operation_history").and_then(Value::as_object) else {
        return false;
    };
    let exact_keys = |value: &Value, keys: &[&str]| {
        value.as_object().is_some_and(|object| {
            object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
        })
    };
    // Accept only the host's known first-attempt advisory shape. Preserve the
    // entire value if a producer adds, renames or specializes a recovery fact.
    // The current journal records the recovery reason and enqueue outcome.
    // Never hide missing durability, an active recovery or an unfamiliar policy.
    let Some(policy) = history.get("retry_policy").and_then(Value::as_str) else {
        return false;
    };
    match history.len() {
        11 if policy == EARLIER_RETRY_POLICY => {}
        13 if history.get("recovery_reason").is_some_and(Value::is_null)
            && history.get("persistence").and_then(Value::as_str) == Some(crate::ToolHistoryPersistence::Queued.as_str())
            && policy == operation_history::RETRY_POLICY => {}
        _ => return false,
    }
    let (Some(instance), Some(origin)) = (
        history.get("instance"),
        history.get("parameters_and_original_result"),
    ) else { return false };
    exact_keys(instance, &[
        "thread_id", "turn_id", "call_id", "source", "strategy", "operation",
        "input_revision", "backend", "effective_input_known", "configuration_revision",
        "observed_state_revision", "outcome", "failure_code", "fingerprint",
    ])
        && exact_keys(origin, &["thread_id", "turn_id", "call_id"])
        && ["thread_id", "turn_id", "call_id"].into_iter().all(|key| origin[key] == instance[key])
        && history.get("version").and_then(Value::as_u64) == Some(1)
        && history.get("grouping").and_then(Value::as_str) == Some(operation_history::FAILURE_GROUPING)
        && history.get("state_coverage").and_then(Value::as_str) == Some(operation_history::STATE_COVERAGE)
        && history.get("previous_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("previous_unsuccessful_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("unchanged_unsuccessful_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("last_unsuccessful_attempt").is_some_and(Value::is_null)
        && history.get("recovery_required").and_then(Value::as_bool) == Some(false)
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
