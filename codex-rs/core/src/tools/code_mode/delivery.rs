//! Final-answer delivery admission and proof that required evidence was recovered.

use std::sync::Arc;

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolPayload;

use super::CodeModeService;
use super::command_control::cancellation_confirmed;
use super::delivery_recovery::DeliveryArtifactCoverage;
use super::delivery_recovery::delivery_recovery_refusal;
use super::delivery_recovery::recoverable_command_log_byte_omissions;
use super::execute_handler;

/// A finished answer whose delivery waited only on evidence recovery. Once the
/// evidence is recovered, a deliver cell that prints nothing delivers it
/// unchanged, so the model does not compose the same answer twice.
pub(super) struct RetainedDeliveryAnswer {
    delivery: execute_handler::ValidatedDelivery,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
}

pub(super) struct CodeModeDeliveryIntent {
    turn_id: String,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    limit: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeliveryObservation {
    CancelledPassiveWait((u32, uuid::Uuid)),
    CollectedTerminalStreams((u32, uuid::Uuid)),
    ScopedArtifactRecovery,
}

impl CodeModeService {
    pub(in crate::tools) fn record_cell_turn(&self, cell_id: &CellId, turn_id: &str) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            metrics.turn_id = Some(turn_id.to_string());
        }
    }

    pub(in crate::tools) fn bind_cell_delivery_turn(&self, cell_id: &CellId, turn: &TurnContext) {
        // Admission and terminal sealing already share this owner. A late
        // execute registration cannot resurrect a retired turn's obligations.
        if !turn.tool_call_acceptance.try_accept(|| {
            self.record_cell_turn(cell_id, &turn.sub_id);
            true
        }) && let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            metrics.delivery_retired = true;
        }
    }

    pub(crate) fn retire_delivery_turn(&self, turn_id: &str) {
        self.seal_completed_cells();
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.closed_recovery.remove(turn_id);
        admission.retained_answers.remove(turn_id);
        for metrics in admission
            .cells
            .values_mut()
            .filter(|metrics| metrics.turn_id.as_deref() == Some(turn_id))
        {
            metrics.delivery_retired = true;
            metrics.delivery_intent = None;
            metrics.delivery_recovery.clear();
        }
        for metrics in admission.terminal_cells.values_mut().filter(|metrics| metrics.turn_id.as_deref() == Some(turn_id)) {
            metrics.delivery_retired = true;
            metrics.delivery_intent = None;
            metrics.delivery_recovery.clear();
        }
    }

    pub(in crate::tools) fn record_delivery_intent(
        &self,
        cell_id: &CellId,
        turn: &TurnContext,
        input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
    ) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            if metrics.delivery_retired {
                return;
            }
            metrics.delivery_intent = Some(CodeModeDeliveryIntent {
                turn_id: turn.sub_id.clone(),
                input_activity,
                schema: turn.final_output_json_schema.clone(),
                limit: metrics
                    .output_budget
                    .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            });
            metrics.turn_id = Some(turn.sub_id.clone());
        }
    }

    // Called while the plan update itself is the only unsettled nested call.
    // This only permits requesting reconciliation; publication still runs the
    // ordinary revision, input, validation and delivery checks.
    pub(in crate::tools) fn checked_plan_delivery(&self, cell_id: &str, turn: &TurnContext) -> bool {
        let admission = self.packet_admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cell) = admission.cells.get(cell_id) else { return false };
        cell.delivery_intent.as_ref().is_some_and(|intent| {
            intent.turn_id == turn.sub_id
                && intent.schema == turn.final_output_json_schema
                && !intent.input_activity.has_changed().unwrap_or(true)
        }) && !cell.delivery_retired && !cell.delivery_blocked
            && cell.pending_delivery_observations.is_empty()
            && cell.first_required_terminal.is_none()
            && cell.pending_recovery_metadata.len() == 1
    }

    pub(super) fn delivery_for_response(
        &self,
        cell_id: &CellId,
        turn: &TurnContext,
        response: &RuntimeResponse,
        command_states: &[JsonValue],
    ) -> Result<Option<execute_handler::ValidatedDelivery>, JsonValue> {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.restore_terminal(cell_id.as_str());
        let Some(metrics) = admission.cells.get_mut(cell_id.as_str()) else {
            return Ok(None);
        };
        if metrics.delivery_intent.is_some() {
            // An empty runtime yield can still deliver an owner settlement.
            // Keep its proof so the next wait neither re-drains nor re-emits it.
            let observations: std::collections::HashMap<_, _> = command_states.iter()
                .filter_map(|state| Some((state["call_id"].as_str()?, state)))
                .collect();
            metrics.command_states.retain_mut(|current| {
                if let Some(state) = current["call_id"].as_str().and_then(|id| observations.get(id)) {
                    if super::command_control::command_state_proven_success(state) {
                        return false;
                    }
                    current.clone_from(*state);
                    if let Some(current) = current.as_object_mut() {
                        current.remove("unobserved_settlement_output");
                    }
                }
                true
            });
        }
        if let RuntimeResponse::Yielded { content_items, .. }
        | RuntimeResponse::ExplicitYield { content_items, .. } = response
        {
            // A partial visible answer cannot safely be delivered again, or
            // reconstructed from an incomplete tail. Empty yields retain intent.
            let requested = metrics.delivery_intent.is_some();
            if !content_items.is_empty() {
                metrics.delivery_intent = None;
            }
            return if requested {
                Err(serde_json::json!({"category":if content_items.is_empty() {
                "cell_running" } else { "partial_output" }, "cell_id":cell_id.as_str()}))
            } else {
                Ok(None)
            };
        }
        let Some(intent) = metrics.delivery_intent.take() else {
            return Ok(None);
        };
        let limit = intent.limit.min(metrics.output_budget.unwrap_or(intent.limit));
        drop(admission);

        let command_refusal = command_states.iter().find(|state| {
            // Absence of a running flag is not terminal proof. The command
            // owner must settle execution and deferred work affirmatively.
            state.get("execution_state").and_then(JsonValue::as_str) != Some("exited")
                || state["unobserved_settlement_output"] == true
                || state.get("session_id").is_some_and(|id| !id.is_null())
                || state.get("process_exited").and_then(JsonValue::as_bool) != Some(true)
                || !(state.get("exit_code").and_then(JsonValue::as_i64) == Some(0)
                    || ((state["search_no_match"] == true || (state["outcome"] == "differences_found" && state["success"] == true)) && state["exit_code"] == 1)
                    || cancellation_confirmed(state))
                || state.get("error").is_some_and(|error| !error.is_null())
                || state
                    .get("pending_deferred_completions")
                    .is_some_and(|pending| !pending.as_array().is_some_and(Vec::is_empty))
        }).map(|state| {
            let category = if state["unobserved_settlement_output"] == true {
                "command_output_unobserved"
            } else if state
                .get("pending_deferred_completions")
                .is_some_and(|pending| !pending.as_array().is_some_and(Vec::is_empty))
            {
                "deferred_work_pending"
            } else if state["execution_state"] == "running" || state["session_id"].is_number() {
                "command_running_or_draining"
            } else {
                "command_failed_or_unverified"
            };
            serde_json::json!({"category":category, "session_id":state["session_id"],
                "execution_state":state["execution_state"], "exit_code":state["exit_code"]})
        });

        // Rendering can copy media, tokenize text, and invoke the schema
        // validator. Recheck the live turn state under the admission lock
        // before using that result or saving it for a later empty retry.
        let delivery = command_refusal.is_none().then(|| {
            execute_handler::schema_validated_delivery(response, limit, intent.schema.as_deref())
        });
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(metrics) = admission.metrics(cell_id.as_str()) else {
            return Ok(None);
        };
        let refusal = if intent.turn_id != turn.sub_id || metrics.delivery_retired || metrics.turn_id.as_deref() != Some(turn.sub_id.as_str()) {
            Some("turn_changed")
        } else if intent.schema != turn.final_output_json_schema {
            Some("schema_changed")
        } else if intent.input_activity.has_changed().unwrap_or(true) {
            Some("input_changed")
        } else if metrics.delivery_blocked || !metrics.pending_delivery_observations.is_empty() {
            Some("nested_work_failed_or_incomplete")
        } else if !metrics.pending_recovery_metadata.is_empty() {
            // An admitted call whose script-side wait ended (deadline or
            // cancellation) may still be settling. The script finishing is
            // not that call's outcome, so its effects are still unknown.
            Some("nested_work_unsettled")
        } else if metrics.first_required_terminal.is_some() {
            Some("required_tool_failed")
        } else {
            None
        };
        if let Some(category) = refusal {
            return Err(serde_json::json!({"category":category}));
        }
        if let Some(refusal) = command_refusal {
            return Err(refusal);
        }
        if metrics.output_budget.is_some_and(|budget| budget < limit) {
            return Err(serde_json::json!({"category":"output_budget_changed"}));
        }
        let Some(delivery) = delivery else {
            return Ok(None);
        };

        let obligations = || {
            admission
                .cells
                .values()
                .chain(admission.terminal_cells.values())
                .filter(|metrics| metrics.turn_id.as_deref() == Some(turn.sub_id.as_str()))
                .flat_map(|metrics| metrics.delivery_recovery.iter())
                .chain(
                    admission.closed_recovery.get(&turn.sub_id).into_iter().flatten()
                        .flat_map(|cell| cell.iter()),
                )
        };
        if obligations().any(|(_, coverage)| !coverage.recovered()) {
            let mut refusal = delivery_recovery_refusal(obligations());
            if let Ok(delivery) = delivery {
                admission.retained_answers.clear();
                admission.retained_answers.insert(
                    turn.sub_id.clone(),
                    RetainedDeliveryAnswer {
                        delivery,
                        schema: intent.schema.clone(),
                        input_activity: intent.input_activity,
                    },
                );
            }
            if admission.retained_answers.contains_key(&turn.sub_id) {
                refusal["retained_answer"] = "kept; once recovered, a deliver cell that prints nothing delivers it unchanged. Print a new answer instead if the recovered evidence changes it.".into();
            }
            return Err(refusal);
        }
        let retained_answers = &mut admission.retained_answers;
        let mut refusal = match delivery {
            Ok(delivery) => {
                retained_answers.remove(&turn.sub_id);
                return Ok(Some(delivery));
            }
            Err(refusal) => refusal,
        };
        let Some(retained) = retained_answers.get(&turn.sub_id) else {
            return Err(refusal);
        };

        let empty_retry = refusal["category"] == "empty_output";
        // A retained answer is usable only while the input and schema it
        // was validated against are still current, regardless of retry output.
        if retained.schema != intent.schema || retained.input_activity.has_changed().unwrap_or(true)
        {
            retained_answers.remove(&turn.sub_id);
            return if empty_retry {
                Err(serde_json::json!({"category":"retained_answer_stale",
                    "reason":"input or the output schema changed after the refusal; print the answer"}))
            } else {
                Err(refusal)
            };
        }
        if !empty_retry {
            // Refuse invalid replacement output without consuming the prior answer.
            refusal["retained_answer"] = "kept".into();
            return Err(refusal);
        }
        let required_tokens = retained.delivery.text_tokens;
        if required_tokens > limit {
            // A smaller retry budget does not invalidate an otherwise fresh
            // answer. Keep it for another empty retry with an adequate budget.
            return Err(serde_json::json!({"category":"output_budget", "limit":limit,
                "required_tokens":required_tokens, "retained_answer":"kept"}));
        }
        Ok(retained_answers.remove(&turn.sub_id).map(|retained| retained.delivery))
    }

    pub(super) fn record_delivery_evidence(
        &self,
        cell_id: &CellId,
        tool_name: &ToolName,
        (artifact_required, artifact): (bool, Option<(String, String, u64)>),
        signal: Option<&JsonValue>,
        value: &JsonValue,
        recovery_only: bool,
    ) -> Option<JsonValue> {
        // Parse and hash before taking the admission guard: a result can be
        // several MiB, and every packet transition in the session waits on it.
        let exact = match (artifact_required, artifact.as_ref()) {
            (true, Some((_, sha256, _))) => {
                let text = value.as_str().or_else(|| value["output"].as_str());
                text.is_some_and(|text| hex::encode(Sha256::digest(text.as_bytes())) == *sha256)
                    || {
                        let parsed =
                            text.and_then(|text| serde_json::from_str::<JsonValue>(text).ok());
                        codex_tools::CanonicalToolResult::json(
                            parsed.as_ref().unwrap_or(value).clone(),
                        )
                        .sha256
                            == *sha256
                    }
            }
            _ => false,
        };
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metrics = admission.metrics_mut(cell_id.as_str())?;
        // An originating producer obligation is explicitly full coverage.
        // Only the bounded selector branch below records selector-scoped debt.
        let originating_artifact_id = if artifact_required && !recovery_only {
            if let Some((id, sha256, bytes)) = artifact {
                let coverage = metrics
                    .delivery_recovery
                    .entry(id.clone())
                    .or_insert_with(|| DeliveryArtifactCoverage {
                        sha256: sha256.clone(),
                        bytes,
                        ranges: Vec::new(),
                        required_ranges: Vec::new(),
                    });
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.required_ranges.clear();
                    if exact {
                        coverage.cover([(0, bytes)]);
                    }
                    Some(id)
                } else {
                    metrics.delivery_blocked = true;
                    None
                }
            } else {
                // Without authenticated identity, a later arbitrary read cannot
                // prove this missing canonical output was recovered.
                metrics.delivery_blocked = true;
                None
            }
        } else {
            None
        };
        if !recovery_only && value["complete"] == false
            && let (Some(id), Some(sha256), Some(bytes), Some(results)) = (
                value["artifact_id"].as_str(),
                value["canonical_sha256"].as_str(),
                value["canonical_bytes"].as_u64(),
                value["results"].as_array(),
            )
        {
            let range = |result: &JsonValue| {
                let start = result["canonical_range"]["start"].as_u64()?;
                let end = result["canonical_range"]["end"].as_u64()?;
                (start <= end && end <= bytes).then_some((start, end))
            };
            // A selector error makes the whole read incomplete without hiding
            // the selections that were delivered. Only unfinished results owe
            // recovery; finished ones already delivered their exact ranges.
            let omissions = (tool_name == &ToolName::plain("read_tool_output"))
                .then(|| recoverable_command_log_byte_omissions(value))
                .flatten();
            let omission_bounds_known = omissions.is_some();
            let mut required_ranges = omissions.unwrap_or_default();
            let mut delivered_ranges = Vec::new();
            let mut unauthenticated = false;
            for result in results {
                match (result["complete"] == true, range(result)) {
                    (true, delivered) => delivered_ranges.extend(delivered),
                    (false, Some((start, end)))
                        if tool_name == &ToolName::plain("read_tool_output")
                            && value["historical_authenticity"] == "unverified"
                            && value["retained_artifact_complete"] == true
                            && result["status"] == "ok"
                            && result["selector"]["kind"] == "bytes"
                            && result["selector"]["start"].as_u64() == Some(start)
                            && result["continuation"]["kind"] == "bytes"
                            && result["continuation"]["start"].as_u64() == Some(end)
                            && result["exact_bytes"].as_u64() == Some(end - start)
                            && (result["text"].is_string() || result["data_base64"].is_string())
                            && let Some(limit) = result["selector"]["end"].as_u64()
                            && end < limit && limit <= bytes
                            && result["continuation"]["end"].as_u64() == Some(limit) =>
                    {
                        // A native command-log page names the delivered prefix,
                        // not the debt, in canonical_range. Owe the full window
                        // and credit only the prefix present in this receipt.
                        required_ranges.push((start, limit));
                        delivered_ranges.push((start, end));
                    }
                    (false, Some(required)) => required_ranges.push(required),
                    (false, None)
                        if omission_bounds_known && result["status"] == "aggregate_omitted" => {
                        // The native continuation named the whole omitted window above.
                    }
                    (false, None) => unauthenticated = true,
                }
            }
            if unauthenticated {
                // A cursor without authenticated ranges is not proof of exact
                // coverage. Do not make an incomplete search deliverable.
                metrics.delivery_blocked = true;
            } else if !required_ranges.is_empty() {
                let coverage = match metrics.delivery_recovery.entry(id.to_string()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let mut coverage = DeliveryArtifactCoverage {
                            sha256: sha256.to_string(),
                            bytes,
                            ..Default::default()
                        };
                        coverage.add_required_ranges(required_ranges);
                        entry.insert(coverage)
                    }
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        let coverage = entry.into_mut();
                        if coverage.sha256 != sha256 || coverage.bytes != bytes {
                            // Never merge selections from inconsistent coordinate spaces.
                            metrics.delivery_blocked = true;
                        } else if !coverage.required_ranges.is_empty() {
                            coverage.add_required_ranges(required_ranges);
                        }
                        coverage
                    }
                };
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.cover(delivered_ranges);
                }
            }
        }
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
            && let Some(coverage) = metrics.delivery_recovery.get_mut(id)
        {
            coverage.observe(evidence);
        }
        // Reuse the scoped missing-range planner after crediting exact bytes.
        // Even a whole-artifact obligation only needs its remaining gaps.
        let recovery = originating_artifact_id.and_then(|id| {
            let coverage = metrics.delivery_recovery.get(&id)?;
            let refusal = delivery_recovery_refusal(std::iter::once((&id, coverage)));
            refusal["recovery"].as_array()?.first().cloned()
        });
        // Keep only unresolved ownership. Exact data and resolved recovery stay
        // in the existing evidence/history owners, not a growing cell ledger.
        metrics
            .delivery_recovery
            .retain(|_, coverage| !coverage.recovered());
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
        {
            // Authenticated recovery is turn evidence, not a property of the
            // cell that happened to perform the read. Reconcile live siblings
            // under the same owner/lock as closed obligations.
            let turn_id = admission
                .metrics(cell_id.as_str())
                .and_then(|cell| cell.turn_id.clone());
            if let Some(turn_id) = turn_id {
                for cell in admission
                    .cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(&turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
                for cell in admission
                    .terminal_cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(&turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
            }
            admission.closed_recovery.retain(|_, cells| {
                cells.retain_mut(|coverage| {
                    if let Some(required) = coverage.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            coverage.remove(id);
                        }
                    }
                    !coverage.is_empty()
                });
                !cells.is_empty()
            });
        }
        recovery
    }
}

// These checks apply only to native write_stdin, never to a script-provided
// status object, another tool's success, or a replay of stdin.
fn passive_delivery_args(tool: &ToolName, payload: &ToolPayload) -> Option<JsonValue> {
    if tool != &ToolName::plain("write_stdin") {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else { return None };
    let args: JsonValue = serde_json::from_str(arguments).ok()?;
    (args["chars"].as_str().is_none_or(str::is_empty)
        && args["terminate"] != true
        && args["close_stdin"] != true
        && args["status_only"] != true
        && args["event_filter"].is_null()).then_some(args)
}

fn delivery_process_handle(args: &JsonValue) -> Option<(u32, uuid::Uuid)> {
    Some((u32::try_from(args["session_id"].as_u64()?).ok()?,
        uuid::Uuid::parse_str(args["incarnation"].as_str()?).ok()?))
}

pub(super) fn cancelled_passive_delivery_wait(
    tool: &ToolName,
    payload: &ToolPayload,
    failure: &codex_protocol::tool_failure::ToolFailure,
) -> Option<DeliveryObservation> {
    use codex_protocol::tool_failure::{ToolEffectsState, ToolFailureCode};
    let args = passive_delivery_args(tool, payload)?;
    if failure.code != ToolFailureCode::Cancelled
        || failure.effects == ToolEffectsState::Reported
        || !args["wait_for_output"].as_bool().unwrap_or_else(|| args["yield_time_ms"].is_null())
    {
        return None;
    }
    let [operation] = failure.live_operations.as_slice() else { return None };
    if operation.tool != "write_stdin" || operation.arguments["chars"] != "" {
        return None;
    }
    let handle = delivery_process_handle(&args)?;
    (delivery_process_handle(&operation.arguments) == Some(handle))
        .then_some(DeliveryObservation::CancelledPassiveWait(handle))
}

pub(super) fn collected_delivery_streams(
    tool: &ToolName,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<DeliveryObservation> {
    let args = passive_delivery_args(tool, payload)?;
    // recover_streams asks for the closed owner's cumulative snapshot, not
    // just a later poll's delta. A status, cap-reduced, or still-draining
    // result cannot prove that the original observation debt is gone.
    if args["recover_streams"] != true
        || result["execution_state"] != "exited"
        || result["process_exited"] != true
        || !result["session_id"].is_null()
        || result["exit_code"] != 0
        || !result["error"].is_null()
        || result["output_reduced"] == true
        || result["streams_complete"] != true
        || !result["stdout"].is_string()
        || !result["stderr"].is_string()
    {
        return None;
    }
    Some(DeliveryObservation::CollectedTerminalStreams(delivery_process_handle(&args)?))
}
