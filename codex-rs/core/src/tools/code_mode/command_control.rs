//! Nested command lifecycle controls and model-visible recovery receipts.

use codex_code_mode::command_outcome::ExecutionState;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tool_artifacts::RetentionLimitReason;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use crate::tools::context::ToolPayload;

use super::CodeModePacketReceipt;
use super::ExecContext;
use super::command_owns_work;
use super::command_result_state;

impl super::CodeModeService {
    /// An interrupted observer or an explicit yield does not release the
    /// script's output cursor. Both live and sealed, unobserved packets retain
    /// their parent identity until the dispatch lease closes.
    pub(crate) fn reserves_command_collection(&self, turn_id: &str, parent: &str) -> bool {
        // The process store already owns its scan. Never queue on packet
        // admission or take bytes while observation custody is uncertain.
        let packets = match self.packet_admission.try_lock() {
            Ok(packets) => packets,
            Err(std::sync::TryLockError::WouldBlock) => return true,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        packets.turn_cells(turn_id).any(|cell| cell.parent_call_id.as_deref() == Some(parent))
    }
}

pub(super) fn refresh_ready_command_states(exec: &ExecContext, packet: &mut CodeModePacketReceipt) {
    use codex_tools::ToolOutput;
    if exec.session.command_completion_requires_hook() {
        // A first terminal observation must run the original command's hook
        // through write_stdin's lifecycle. Ready-only projection cannot own it.
        return;
    }
    for state in &mut packet.command_states {
        let Some(process_id) = state["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()) else { continue; };
        let Some(incarnation) = state.pointer("/session_capabilities/incarnation")
            .and_then(JsonValue::as_str).and_then(|id| uuid::Uuid::parse_str(id).ok()) else { continue; };
        let Some(result) = exec.session.services.unified_exec_manager.try_finish_for_packet(
            process_id, incarnation, exec.turn.model_info.truncation_policy.into(),
            Some(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS),
        ) else { continue; };
        let result = result.code_mode_result(&ToolPayload::Function { arguments: "{}".into() });
        let Some(mut refreshed) = command_result_state(&result) else { continue; };
        // Completion proof may be fresh even though the script saw only a live
        // handle. New output still needs model attention before direct delivery.
        if result["output"].as_str().is_some_and(|output| !output.is_empty())
            || result["output_reduced"] == true
        {
            refreshed["unobserved_settlement_output"] = true.into();
        }
        for key in ["call_id", "tool", "polled_session_id", "pending_deferred_completions"] {
            if let Some(value) = state.get(key) { refreshed[key] = value.clone(); }
        }
        // Ready-only settlement has no handler preflight context of its own.
        if refreshed.get("repair").is_none()
            && let Some(repair) = state.get("repair")
        {
            refreshed["repair"] = repair.clone();
        }
        packet.post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_command_settlement": {
                "call_id": state["call_id"], "polled_session_id": process_id,
                "incarnation": incarnation, "result": result,
                "notice": "This ready-only owner settlement supersedes the earlier command snapshot; no command was rerun.",
            }}).to_string(),
        });
        retain_observations(state, &mut refreshed);
        *state = refreshed;
    }
}

pub(super) fn retain_observations(previous: &mut JsonValue, next: &mut JsonValue) {
    let mut history = previous.as_object_mut()
        .and_then(|fields| fields.remove("prior_command_observations"))
        .unwrap_or_else(|| serde_json::json!([]));
    let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(previous);
    if facts.failure || (previous["output_reduced"] == true && previous["display_suppressed"] != true) {
        // The newer receipt owns liveness, not earlier per-call failures or
        // omitted byte ranges. Never advertise an obsolete continuation.
        if let Some(fields) = previous.as_object_mut() {
            for key in ["session_id", "session_capabilities", "continuation", "environment_receipt"] {
                fields.remove(key);
            }
        }
        if let Some(history) = history.as_array_mut() {
            history.push(previous.take());
        }
    }
    if history.as_array().is_some_and(|values| !values.is_empty()) {
        next["prior_command_observations"] = history;
    }
}

pub(super) fn command_control_receipts(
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
                    text: format!("Running command session_id: {}", state["session_id"]),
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
                if state["process_exited"] == true {
                    for key in ["process_exited", "exit_code", "output_drained"] {
                        if let Some(value) = state.get(key) {
                            receipt[key] = value.clone();
                        }
                    }
                }
                if !has_capabilities {
                    receipt.as_object_mut().unwrap().remove("session_capabilities");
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
                        receipt["completion"] = concat!(
                            "Continue independent work without status polls. A ready result may accompany a later tool result. ",
                            "If still needed, use await_command(r) on the original receipt, not a relaunch. ",
                            "For one observation use await tools.manage_process(r.continuation.arguments); ",
                            "put any yield_time_ms inside r.continuation.arguments.arguments.",
                        ).into();
                    } else if caps["stdin"] == true {
                        receipt["completion"] = "Input is open. Supply any required input or EOF through this owner before waiting for exit.".into();
                    }
                }
                items.push(FunctionCallOutputContentItem::InputText { text: receipt.to_string() });
            }
        }
        // A failed stage can have owner advice even when a later shell stage
        // made the script exit zero. Preserve it without reclassifying the exit.
        if let Some(repair) = state["repair"].as_str().filter(|repair| {
            !visible.repairs.contains(repair)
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
            let mut receipt = serde_json::json!({
                "nested_command_display_reduced": true,
                "call_id": state["call_id"],
                "cumulative_streams_complete": state["streams_complete"],
                "exit_code": state["exit_code"],
            });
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
                    recovery["tool"] == "read_tool_output"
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
    fn new(values: &'a [JsonValue]) -> Self {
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

fn recovery_artifact(recovery: &JsonValue) -> Option<&str> {
    recovery.pointer("/arguments/artifact_id").and_then(JsonValue::as_str)
}

/// Remove nondeterministic diagnostics, not lifecycle or recovery controls.
/// The unprojected result has already been retained for session diagnostics.
pub(super) fn script_visible_nested_result(
    mut value: JsonValue,
    call_id: &str,
    position: usize,
) -> JsonValue {
    if let Some(object) = value.as_object_mut() {
        for key in [
            "wall_time_seconds",
            "original_token_count",
            "original_token_count_is_approximate",
        ] {
            object.remove(key);
        }
        if object.contains_key("chunk_id") {
            let mut hash = Sha256::new();
            hash.update(b"command-chunk-v1\0");
            hash.update((call_id.len() as u64).to_be_bytes());
            hash.update(call_id.as_bytes());
            hash.update((position as u64).to_be_bytes());
            object.insert("chunk_id".to_string(), hex::encode(hash.finalize()).into());
        }
    }
    value
}

pub(super) fn nested_command_state(
    tool_name: Option<&ToolName>,
    call_id: &str,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<JsonValue> {
    let tool_name = tool_name?;
    // A native reuse receipt is settled historical evidence, not a process
    // lifecycle event. Keep the raw receipt and validation accounting, but
    // don't project it as an unstarted command failure or block delivery on it.
    if crate::validation_task::is_compilation_evidence_reuse(result) {
        return None;
    }
    let mut state = command_result_state(result)?;
    state["call_id"] = call_id.into();
    state["tool"] = tool_name.name.clone().into();
    if let ToolPayload::Function { arguments } = payload
        && let Ok(arguments) = serde_json::from_str::<JsonValue>(arguments)
    {
        if tool_name.name == "write_stdin" {
            state["polled_session_id"] = arguments["session_id"].clone();
            state["incarnation"] = arguments["incarnation"].clone();
        }
        // Display intent is not a claim that the script consumed the result.
        if arguments["max_output_tokens"] == 0
            && result["streams_complete"] == true
            && result["exit_code"] == 0
            && result["process_exited"] == true
            && result["session_id"].is_null()
            && result["error"].is_null()
        {
            state["display_suppressed"] = true.into();
        }
    }
    Some(state)
}

/// Completed successful commands already have exact packet/history custody.
pub(super) fn command_state_proven_success(state: &JsonValue) -> bool {
    codex_code_mode::command_outcome::CommandOutcome::from_receipt(state).settled_success()
        && state["streams_complete"] == true
        && state["unobserved_settlement_output"] != true
        && state["output_reduced"] != true
}

pub(super) fn command_state_session(state: &JsonValue) -> Option<&JsonValue> {
    state
        .get("polled_session_id")
        .filter(|value| !value.is_null())
        .or_else(|| state.get("session_id").filter(|value| !value.is_null()))
}
