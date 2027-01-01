//! Owns the command receipts added when a script did not print them.

use codex_code_mode::command_outcome::ExecutionState;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tool_artifacts::RetentionLimitReason;
use serde_json::Value as JsonValue;

use super::super::command_owns_work;

pub(crate) const RUNNING_COMMAND_SESSION_ID: &str = "Running command session_id: ";
const CLOSED_INPUT_COMPLETION: &str =
    "Continue other work; the result normally arrives by itself with a later tool result. Do not poll, start it again or edit files it reads.";
const OPEN_INPUT_COMPLETION: &str =
    "Input is open. Supply any required input or EOF through this owner before waiting for exit.";

pub(in crate::tools::code_mode) fn command_control_receipts(
    states: &[JsonValue],
    visible: &str,
    completed_cleanly: bool,
) -> Vec<FunctionCallOutputContentItem> {
    let mut items = Vec::new();
    if states.is_empty() {
        return items;
    }
    let parsed = visible.lines()
        .filter_map(|line| serde_json::from_str::<JsonValue>(line).ok())
        .collect::<Vec<_>>();
    let text = visible;
    let visible = VisibleCommandControls::new(&parsed);
    // A zero text budget must not erase the only handle for still-owned work.
    for state in states {
        // A terminal process may still own an undrained pipe. Its handle is
        // actionable until the command owner removes it, even after exit.
        if command_owns_work(state) && !visible.shows_session_handle(state) {
            let has_capabilities = state["session_capabilities"].is_object();
            let running = state["execution_state"] == ExecutionState::Running.as_str();
            if !has_capabilities && running {
                items.push(FunctionCallOutputContentItem::InputText {
                    text: format!("{RUNNING_COMMAND_SESSION_ID}{}", state["session_id"]),
                });
            }
            if has_capabilities || state["process_exited"] == true {
                let mut receipt = serde_json::json!({
                    "call_id": state["call_id"],
                    "session_id": state["session_id"],
                    "session_capabilities": state["session_capabilities"],
                    "continuation": state["continuation"],
                });
                receipt["execution_state"] = state["execution_state"].clone();
                // One look at a running command, without a poll that would collect it.
                if let Some(latest) = state["latest_output"].as_str()
                    && !latest.lines().all(|line| shows_line(text, line))
                {
                    receipt["latest_output"] = latest.into();
                }
                if state["process_exited"] == true {
                    for key in ["process_exited", "exit_code", "output_drained"] {
                        if let Some(value) = state.get(key) {
                            receipt[key] = value.clone();
                        }
                    }
                }
                if !has_capabilities && let Some(receipt) = receipt.as_object_mut() {
                    receipt.remove("session_capabilities");
                }
                let caps = &state["session_capabilities"];
                if running && caps["polling"] == true && caps["close_stdin"] == true
                    && caps["shutdown"].is_null()
                    && caps["observation"]["termination_requested"] != true
                    && state["continuation"].is_object()
                {
                    // Only closed-input non-PTY commands are unattended.
                    // A writable pipe may be waiting for its caller's EOF.
                    if caps["stdin"] == false {
                        receipt["completion"] = CLOSED_INPUT_COMPLETION.into();
                    } else if caps["stdin"] == true {
                        receipt["completion"] = OPEN_INPUT_COMPLETION.into();
                    }
                }
                items.push(FunctionCallOutputContentItem::InputText { text: receipt.to_string() });
            }
        }
        // A failed stage can have owner advice even when a later shell stage
        // made the script exit zero. Preserve it without reclassifying the exit.
        if let Some(repair) = state["repair"].as_str().filter(|repair| {
            // The preview of a failed command ends with its advice.
            !visible.repairs.contains(repair)
                && !parsed.iter().any(|shown| shown["call_id"].is_string()
                    && shown["call_id"] == state["call_id"]
                    && shown["result"].as_str().is_some_and(|text| text.ends_with(*repair)))
        }) {
            items.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "nested_command_diagnostic": true,
                    "call_id": state["call_id"],
                    "repair": repair,
                }).to_string(),
            });
        }
        // Printing only result.output must not discard the recovery route for
        // bytes omitted by the nested command, even if the outer packet fits.
        if state["output_reduced"] == true
            && !(completed_cleanly && state["display_suppressed"] == true)
        {
            // Most readers of a successful command never open its log: name it, no more.
            if state["exit_code"] == 0 && state["success"] != false && !command_owns_work(state)
                && state["raw_output_artifact_error"].is_null()
                && state["raw_output_artifact_retention_limit_hit"] != true
                && let Some(id) = state["raw_output_artifact_id"].as_str()
            {
                if !visible.artifacts.contains_key(id) {
                    items.push(FunctionCallOutputContentItem::InputText {
                        text: serde_json::json!({
                            "nested_command_display_reduced": true,
                            "call_id": state["call_id"],
                            "raw_output_artifact_id": id,
                        }).to_string(),
                    });
                }
                continue;
            }
            let mut receipt = serde_json::json!({
                "nested_command_display_reduced": true,
                "call_id": state["call_id"],
                "cumulative_streams_complete": state["streams_complete"],
                "exit_code": state["exit_code"],
            });
            // What made the command fail, if the script did not print it.
            if let Some(lines) = state["failure_lines"].as_array() {
                let unseen = lines.iter()
                    .filter(|line| line.as_str().is_some_and(|line| !shows_line(text, line)))
                    .collect::<Vec<_>>();
                if !unseen.is_empty() {
                    receipt["failure_lines"] = serde_json::json!(unseen);
                }
            }
            if state["streams_complete"] == true {
                receipt["separate_streams"] = serde_json::json!(["stdout", "stderr"]);
            }
            if let Some(artifact_id) = state["raw_output_artifact_id"].as_str() {
                // A shown route does not show that its log stopped at the ceiling.
                if visible.shows_command_recovery(state)
                    && state["raw_output_artifact_retention_limit_reason"] != RetentionLimitReason::PerCommandLogCeiling.as_str()
                {
                    continue;
                }
                if let Some(reference) = state.get("output_reference") {
                    receipt["output_reference"] = reference.clone();
                } else if let Some(bytes) = state["raw_output_artifact_bytes"].as_u64() {
                    receipt["raw_output_artifact_bytes"] = bytes.into();
                }
                if let Some(complete) = state.get("retained_artifact_complete") {
                    receipt["retained_artifact_complete"] = complete.clone();
                }
                // The exact callable recipe already names both the owner and
                // its artifact. Keep the standalone locator for fallback-only
                // receipts or when the recipe names something different.
                let route_names_artifact = state.get("recovery").is_some_and(|recovery| {
                    recovery["tool"] == crate::tools::command_output_artifact::READ_TOOL_OUTPUT_TOOL_NAME
                        && recovery.pointer("/arguments/artifact_id").and_then(JsonValue::as_str)
                            == Some(artifact_id)
                        && recovery.pointer("/arguments/selectors").and_then(JsonValue::as_array)
                            .is_some_and(|selectors| !selectors.is_empty())
                });
                if !route_names_artifact {
                    receipt["artifact_id"] = artifact_id.into();
                    receipt["recovery_tool"] = "read_tool_output".into();
                }
            } else {
                // Do not offer a nonexistent locator or silently imply that
                // omitted bytes can be recovered by another tool call.
                receipt["recovery_available"] = false.into();
            }
            if let Some(error) = state["raw_output_artifact_error"].as_str() {
                receipt["raw_output_artifact_error"] =
                    codex_utils_string::truncate_middle_chars(error, 256).into();
            }
            // The command owner already knows the omitted range. Preserve its
            // executable recovery route, not just a locator that forces another
            // discovery round trip or a reread of already delivered bytes.
            if let Some(recovery) = state.get("recovery") {
                receipt["recovery"] = recovery.clone();
            }
            if let Some(scope) = state.get("recovery_scope") {
                receipt["recovery_scope"] = scope.clone();
            }
            if state["raw_output_artifact_retention_limit_hit"] == true {
                receipt["raw_output_artifact_retention_limit_hit"] = JsonValue::Bool(true);
                // The flag alone does not say the retained log is only a prefix.
                for key in ["raw_output_artifact_retention_limit_reason", "missing_bytes_reason"] {
                    if let Some(value) = state.get(key).filter(|value| value.is_string()) {
                        receipt[key] = value.clone();
                    }
                }
            }
            items.push(FunctionCallOutputContentItem::InputText {
                text: receipt.to_string(),
            });
        } else if state["success"] == false && state["output_reduced"] == false
            && state["raw_output_artifact_bytes"].as_u64().is_some_and(|bytes| bytes > 0)
            && state["raw_output_artifact_error"].is_null()
            && state["raw_output_artifact_retention_limit_hit"] != true
            && let Some(id) = state["raw_output_artifact_id"].as_str()
            && !visible.artifacts.contains_key(id)
        {
            // The command returned its whole output to the script, but a caught
            // error may have printed only an exit code. Keep the log reachable.
            items.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "call_id": state["call_id"],
                    "raw_output_artifact_id": id,
                    "recovery_tool": crate::tools::command_output_artifact::READ_TOOL_OUTPUT_TOOL_NAME,
                }).to_string(),
            });
        }
    }
    items
}

/// Index actual JSON values once per rendered candidate. Quoted source/history
/// remains a string, never an independent command or recovery receipt.
#[derive(Default)]
struct VisibleCommandControls<'a> {
    sessions: std::collections::HashMap<u64, Vec<&'a JsonValue>>,
    repairs: std::collections::HashSet<&'a str>,
    recoveries: std::collections::HashMap<Option<&'a str>, Vec<&'a JsonValue>>,
    artifacts: std::collections::HashMap<&'a str, Vec<&'a JsonValue>>,
}

impl<'a> VisibleCommandControls<'a> {
    pub(super) fn new(values: &'a [JsonValue]) -> Self {
        let mut index = Self::default();
        let mut pending = values.iter().collect::<Vec<_>>();
        while let Some(value) = pending.pop() {
            if let Some(id) = value["session_id"].as_u64()
                && value["session_capabilities"].is_object()
            {
                index.sessions.entry(id).or_default().push(value);
            }
            if let Some(repair) = value["repair"].as_str() {
                index.repairs.insert(repair);
            }
            if let Some(recovery) = value.get("recovery") {
                index.recoveries.entry(recovery_artifact(recovery)).or_default().push(value);
            }
            for key in ["artifact_id", "raw_output_artifact_id"] {
                if let Some(id) = value[key].as_str() {
                    index.artifacts.entry(id).or_default().push(value);
                }
            }
            match value {
                JsonValue::Object(fields) => pending.extend(fields.values()),
                JsonValue::Array(items) => pending.extend(items),
                _ => {}
            }
        }
        index
    }

    fn shows_session_handle(&self, state: &JsonValue) -> bool {
        state["session_id"].as_u64()
            .and_then(|id| self.sessions.get(&id))
            .is_some_and(|values| values.iter().any(|value| {
                value.get("session_id") == state.get("session_id")
                    && value.get("execution_state") == state.get("execution_state")
                    && value.get("session_capabilities") == state.get("session_capabilities")
                    && (state["process_exited"] != true
                        || ["process_exited", "exit_code", "output_drained"].iter()
                            .all(|key| value.get(*key) == state.get(*key)))
                    && value["continuation"] == state["continuation"]
                    && (state["execution_state"] == ExecutionState::Running.as_str()
                        || !state["continuation"].is_null())
            }))
    }

    fn shows_command_recovery(&self, state: &JsonValue) -> bool {
        let scope_matches = |value: &JsonValue| {
            ["recovery_scope", "retained_artifact_complete", "exit_code"].iter()
                .all(|key| state.get(*key).is_none_or(|v| value.get(*key) == Some(v)))
                && state.get("streams_complete").is_none_or(|v| {
                    value.get("cumulative_streams_complete").or_else(|| value.get("streams_complete")) == Some(v)
                })
                && match state["output_reference"].as_object() {
                    Some(fields) => fields.iter().all(|(key, v)| value["output_reference"].get(key) == Some(v)),
                    None => state.get("raw_output_artifact_bytes")
                        .is_none_or(|v| value.get("raw_output_artifact_bytes") == Some(v)),
                }
        };
        let candidates = state["raw_output_artifact_id"].as_str()
            .and_then(|id| self.artifacts.get(id));
        if let Some(recovery) = state.get("recovery") {
            if self.recoveries.get(&recovery_artifact(recovery)).is_some_and(|values| {
                values.iter().any(|value| scope_matches(value) && value.get("recovery") == Some(recovery))
            }) {
                return true;
            }
            let Some(selectors) = recovery.pointer("/arguments/selectors").and_then(JsonValue::as_array)
            else {
                return false;
            };
            candidates.is_some_and(|values| values.iter().any(|value| {
                scope_matches(value)
                    && value.get("raw_output_artifact_id") == state.get("raw_output_artifact_id")
                    && matches!(selectors.as_slice(), [selector] if value.get("recovery_selector") == Some(selector))
            }))
        } else {
            candidates.is_some_and(|values| values.iter().any(|value| scope_matches(value)))
        }
    }
}

/// Printed as plain text or inside a JSON string.
fn shows_line(visible: &str, line: &str) -> bool {
    let line = line.trim();
    visible.contains(line) || serde_json::to_string(line).is_ok_and(|json| visible.contains(json.trim_matches('"')))
}

fn recovery_artifact(recovery: &JsonValue) -> Option<&str> {
    recovery.pointer("/arguments/artifact_id").and_then(JsonValue::as_str)
}
