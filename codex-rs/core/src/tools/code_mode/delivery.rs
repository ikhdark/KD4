//! Final-answer delivery admission and proof that required evidence was recovered.

use std::sync::Arc;

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;

use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolPayload;

use super::CodeModeService;
use codex_code_mode::command_outcome::CommandOutcome;
use super::delivery_recovery::delivery_recovery_refusal;

mod evidence;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeliveryRefusal {
    CellRunning,
    RuntimeError,
    OutputLoss,
    Terminated,
    UnsupportedMedia,
    EmptyOutput,
    OutputBudget,
    FailedOutput,
    OutputTruncated,
    CompletionSignalUnavailable,
    PartialOutput,
    CommandOutputUnobserved,
    DeferredWorkPending,
    CommandRunningOrDraining,
    CommandFailedOrUnverified,
    TurnChanged,
    SchemaChanged,
    InputChanged,
    NestedWorkFailedOrIncomplete,
    NestedWorkUnsettled,
    RequiredToolFailed,
    OutputBudgetChanged,
    RetainedAnswerStale,
    EvidenceRecoveryPending,
    CandidateReviewGap,
}

pub(super) struct ValidatedDelivery {
    pub(super) text: String,
    pub(super) text_tokens: usize,
    review: Option<crate::session::candidate_review::DeliveryScope>,
}

fn direct_delivery_text(
    response: &codex_code_mode::RuntimeResponse,
    limit: usize,
) -> Result<ValidatedDelivery, serde_json::Value> {
    use codex_code_mode::FunctionCallOutputContentItem;
    let content_items = match response {
        RuntimeResponse::Result { error_text: Some(_), .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::RuntimeError}));
        }
        RuntimeResponse::Result { output_loss: Some(_), .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::OutputLoss}));
        }
        RuntimeResponse::Result { content_items, .. } => content_items,
        RuntimeResponse::Terminated { .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::Terminated}));
        }
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => {
            return Err(serde_json::json!({"category": DeliveryRefusal::CellRunning}));
        }
    };
    // The runtime's own note precedes every item the cell printed. It is for
    // the author of the cell, not part of the answer.
    let content_items = match content_items.split_first() {
        Some((FunctionCallOutputContentItem::InputText { text }, answer))
            if text.starts_with(codex_code_mode::REGEX_ESCAPES_CORRECTED_NOTICE) => answer,
        _ => content_items.as_slice(),
    };
    let mut parts = Vec::with_capacity(content_items.len());
    let mut text_parts = Vec::new();
    for item in content_items {
        match item {
            FunctionCallOutputContentItem::InputText { text }
            | FunctionCallOutputContentItem::AttributedText { text, .. } => {
                text_parts.push(text.as_str());
                parts.push(text.clone());
            }
            FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                // Use the already-produced media; never fetch or re-encode it.
                // Reject Markdown delimiters/control characters rather than
                // allowing a media URL to introduce additional response text.
                let supported = image_url.split_once(':').is_some_and(|(scheme, rest)| {
                    ((scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
                        && rest.starts_with("//"))
                        || (scheme.eq_ignore_ascii_case("data")
                            && rest
                                .get(..6)
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/")))
                }) || std::path::Path::new(image_url).is_absolute();
                if image_url
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '<' | '>'))
                    || !supported
                {
                    return Err(serde_json::json!({"category":DeliveryRefusal::UnsupportedMedia}));
                }
                parts.push(format!("![image](<{image_url}>)"));
            }
        }
    }
    let message = parts.join("\n");
    if message.trim().is_empty() {
        return Err(serde_json::json!({"category":DeliveryRefusal::EmptyOutput}));
    }
    // Native media already crossed runtime byte admission. Charge only its
    // accompanying text, never base64 image bytes as model text tokens.
    let text_tokens = codex_utils_output_truncation::model_token_count(&text_parts.join("\n"));
    if text_tokens > limit {
        return Err(serde_json::json!({"category":DeliveryRefusal::OutputBudget, "limit":limit}));
    }
    Ok(ValidatedDelivery {
        text: message,
        text_tokens,
        review: None,
    })
}

fn schema_validated_delivery(
    response: &codex_code_mode::RuntimeResponse,
    limit: usize,
    schema: Option<&crate::session::turn_context::PreparedOutputSchema>,
) -> Result<ValidatedDelivery, serde_json::Value> {
    let delivery = direct_delivery_text(response, limit)?;
    if let Some(schema) = schema {
        schema.validate_text(Some(&delivery.text))?;
    }
    Ok(delivery)
}

pub(super) fn attach_delivery(
    exec: &super::ExecContext,
    call_id: &str,
    cell_id: &CellId,
    output: &mut FunctionToolOutput,
    decision: Result<Option<ValidatedDelivery>, JsonValue>,
) {
    attach_delivery_decision(exec, call_id, cell_id, output, decision);
    attach_sealed_receipt_handoff(output, &exec.turn);
}

fn attach_delivery_decision(
    exec: &super::ExecContext,
    call_id: &str,
    cell_id: &CellId,
    output: &mut FunctionToolOutput,
    decision: Result<Option<ValidatedDelivery>, serde_json::Value>,
) {
    let refusal = match decision {
        Ok(None) => return,
        Err(refusal) => refusal,
        Ok(Some(delivery)) => {
            if output.success != Some(true) {
                serde_json::json!({"category":DeliveryRefusal::FailedOutput})
            } else if output
                .essential_inline
                .contains_key(super::VISIBLE_OUTPUT_TRUNCATED_KEY)
            {
                serde_json::json!({"category":DeliveryRefusal::OutputTruncated})
            } else if let Some(signal) = output
                .sampling_request_signal
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                // Unlike a sealed-receipt handoff, this answer passed the cell owner's
                // command and artifact settlement checks.
                if let Some(scope) = delivery.review {
                    scope.admit(&exec.turn, call_id);
                }
                signal.insert("explicit_completion_delivery_verified".into(), true.into());
                signal.insert("explicit_completion_message".into(), delivery.text.into());
                signal.insert("explicit_completion_text_tokens".into(), delivery.text_tokens.into());
                return;
            } else {
                serde_json::json!({"category":DeliveryRefusal::CompletionSignalUnavailable})
            }
        }
    };
    // A pending yield is not a failure. Terminal script errors and
    // termination already have their own failed lifecycle item.
    if !matches!(super::receipt_status(&refusal["category"]),
        Some(DeliveryRefusal::CellRunning | DeliveryRefusal::RuntimeError | DeliveryRefusal::Terminated))
    {
        let category = refusal["category"].as_str().unwrap_or("delivery refused");
        let reason = refusal["reason"].as_str().or_else(|| refusal["message"].as_str());
        let detail = reason.map_or_else(|| category.to_owned(), |reason| format!("{category}: {reason}"));
        exec.report_failure("answer delivery", call_id, cell_id.as_str(), &detail);
    }
    output
        .essential_inline
        .insert("delivery_refused".into(), refusal.clone());
    let item = codex_protocol::models::FunctionCallOutputContentItem::InputText {
        text: serde_json::json!({"delivery_refused":refusal}).to_string(),
    };
    output.body.push(item.clone());
    if let Some(canonical) = &mut output.canonical_body {
        canonical.push(item);
    }
}

/// A cell that sealed the worker's typed receipt has produced the hand-off.
/// Offer it as that turn's result so the settled cell ends the turn; the same
/// completion proof as an explicit delivery still decides whether it is used,
/// and a refused offer leaves the ordinary tool-free final generation.
fn attach_sealed_receipt_handoff(
    output: &mut FunctionToolOutput,
    turn: &crate::session::turn_context::TurnContext,
) {
    if output.success != Some(true) {
        return;
    }
    let Some(sealed) = turn
        .extension_data
        .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
    else {
        return;
    };
    let Some(signal) = output
        .sampling_request_signal
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if signal.contains_key("explicit_completion_message") {
        return;
    }
    let text_tokens = codex_utils_output_truncation::model_token_count(&sealed.handoff);
    signal.insert("explicit_completion_message".into(), sealed.handoff.clone().into());
    signal.insert("explicit_completion_text_tokens".into(), text_tokens.into());
}

/// A finished answer whose delivery waited only on evidence recovery. Once the
/// evidence is recovered, a deliver cell that prints nothing delivers it
/// unchanged, so the model does not compose the same answer twice.
pub(super) struct RetainedDeliveryAnswer {
    delivery: ValidatedDelivery,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
}

pub(super) struct CodeModeDeliveryIntent {
    turn_id: String,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    limit: usize,
    tracker: crate::tools::context::SharedTurnDiffTracker,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeliveryObservation {
    CancelledPassiveWait((u32, uuid::Uuid)),
    CollectedTerminalStreams((u32, uuid::Uuid)),
    ScopedArtifactRecovery,
}

impl super::CodeModePacketAdmission {
    fn review_gap_refusal(&mut self, turn_id: &str, gap: String, prior: Option<JsonValue>) -> JsonValue {
        // Recovery alone cannot make an answer valid after a review gap.
        // Preserve other diagnostics and exact selectors, not an empty retry.
        self.retained_answers.remove(turn_id);
        if let Some(mut refusal) = prior {
            refusal["candidate_review"] = serde_json::json!({"gap":gap});
            refusal
        } else {
            serde_json::json!({"category":DeliveryRefusal::CandidateReviewGap, "reason":gap})
        }
    }
}

impl CodeModeService {
    pub(in crate::tools) fn record_cell_turn(&self, cell_id: &CellId, turn_id: &str) {
        if let Some(metrics) = self.lock_packets()
            .metrics_mut(cell_id.as_str())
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
        }) && let Some(metrics) = self.lock_packets()
            .metrics_mut(cell_id.as_str())
        {
            metrics.delivery_retired = true;
        }
    }

    pub(crate) fn retire_delivery_turn(&self, turn_id: &str) {
        self.seal_completed_cells();
        let mut admission = self.lock_packets();
        admission.closed_recovery.remove(turn_id);
        admission.retained_answers.remove(turn_id);
        for metrics in admission.turn_cells_mut(turn_id) {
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
        tracker: crate::tools::context::SharedTurnDiffTracker,
    ) {
        if let Some(metrics) = self.lock_packets()
            .metrics_mut(cell_id.as_str())
        {
            if metrics.delivery_retired {
                return;
            }
            metrics.delivery_intent = Some(CodeModeDeliveryIntent {
                turn_id: turn.sub_id.clone(),
                input_activity,
                schema: turn.final_output_json_schema.clone(),
                tracker,
                limit: metrics
                    .output_budget
                    .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            });
            metrics.turn_id = Some(turn.sub_id.clone());
        }
    }

    // The last plan response may have been printed in another cell, superseded,
    // or followed by edits. Recheck at terminal delivery, including empty retries.
    pub(super) async fn delivery_review(
        &self,
        cell_id: &str,
        exec: &super::ExecContext,
    ) -> Option<Result<crate::session::candidate_review::DeliveryScope, String>> {
        if exec.turn.session_source.is_non_root_agent() {
            return None;
        }
        let tracker = {
            let mut admission = self.lock_packets();
            let cell = admission.metrics_mut(cell_id)?;
            let intent = cell.delivery_intent.as_ref()?;
            if intent.turn_id != exec.turn.sub_id {
                return None;
            }
            if !cell.pending_calls.is_empty() {
                return Some(Err("Nested work was unsettled when review coverage was checked.".into()));
            }
            Arc::clone(&intent.tracker)
        };
        Some(crate::session::candidate_review::current(&exec.session, &exec.turn, &tracker).await.0)
    }

    // Called while the plan update itself is the only unsettled nested call.
    // This only permits requesting reconciliation; publication still runs the
    // ordinary revision, input, validation and delivery checks.
    pub(in crate::tools) fn checked_plan_delivery(&self, cell_id: &str, turn: &TurnContext) -> bool {
        let admission = self.lock_packets();
        let Some(cell) = admission.cells.get(cell_id) else { return false };
        cell.delivery_intent.as_ref().is_some_and(|intent| {
            intent.turn_id == turn.sub_id
                && intent.schema == turn.final_output_json_schema
                && !intent.input_activity.has_changed().unwrap_or(true)
        }) && !cell.delivery_retired && !cell.delivery_blocked
            && cell.pending_delivery_observations.is_empty()
            && cell.first_required_terminal.is_none()
            && cell.pending_calls.len() == 1
    }

    pub(super) fn delivery_for_response(
        &self,
        cell_id: &CellId,
        turn: &TurnContext,
        response: &RuntimeResponse,
        command_states: &[JsonValue],
        review: Option<Result<crate::session::candidate_review::DeliveryScope, String>>,
    ) -> Result<Option<ValidatedDelivery>, JsonValue> {
        let mut admission = self.lock_packets();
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
            if metrics.delivery_intent.is_none() {
                return Ok(None);
            }
            let category = if content_items.is_empty() {
                DeliveryRefusal::CellRunning
            } else {
                DeliveryRefusal::PartialOutput
            };
            if !content_items.is_empty() {
                metrics.delivery_intent = None;
            }
            return Err(serde_json::json!({"category":category, "cell_id":cell_id.as_str()}));
        }
        // Consume the intent only at the final admission check after rendering.
        let Some(intent) = metrics.delivery_intent.as_ref() else {
            return Ok(None);
        };
        let limit = intent.limit.min(metrics.output_budget.unwrap_or(intent.limit));
        let schema = intent.schema.clone();
        drop(admission);

        let command_refusal = command_states.iter().find_map(|state| {
            // Absence of a running flag is not terminal proof. The command
            // owner must settle execution and deferred work affirmatively.
            let facts = CommandOutcome::from_receipt(state);
            let category = if state["unobserved_settlement_output"] == true {
                DeliveryRefusal::CommandOutputUnobserved
            } else if facts.pending {
                DeliveryRefusal::DeferredWorkPending
            } else if facts.closed() && facts.drained != Some(false) && facts.control_succeeded()
                && !state["prior_command_observations"].as_array().is_some_and(|observations|
                    observations.iter().any(|prior| CommandOutcome::from_receipt(prior).failure))
            {
                return None;
            } else if state["execution_state"] == codex_code_mode::command_outcome::ExecutionState::Running.as_str()
                || state["session_id"].is_number()
            {
                DeliveryRefusal::CommandRunningOrDraining
            } else {
                DeliveryRefusal::CommandFailedOrUnverified
            };
            Some(serde_json::json!({"category":category, "session_id":state["session_id"],
                "execution_state":state["execution_state"], "exit_code":state["exit_code"]}))
        });

        // Rendering can copy media, tokenize text, and invoke the schema
        // validator. Recheck the live turn state under the admission lock
        // before using that result or saving it for a later empty retry.
        let delivery = command_refusal.is_none().then(|| {
            schema_validated_delivery(response, limit, schema.as_deref())
        });
        let mut admission = self.lock_packets();
        let Some(metrics) = admission.metrics_mut(cell_id.as_str()) else {
            return Ok(None);
        };
        let Some(intent) = metrics.delivery_intent.take() else {
            return if metrics.delivery_retired {
                Err(serde_json::json!({"category":DeliveryRefusal::TurnChanged}))
            } else {
                Ok(None)
            };
        };
        let refusal = if intent.turn_id != turn.sub_id || metrics.delivery_retired || metrics.turn_id.as_deref() != Some(turn.sub_id.as_str()) {
            Some(DeliveryRefusal::TurnChanged)
        } else if intent.schema != turn.final_output_json_schema {
            Some(DeliveryRefusal::SchemaChanged)
        } else if intent.input_activity.has_changed().unwrap_or(true) {
            Some(DeliveryRefusal::InputChanged)
        } else if metrics.delivery_blocked || !metrics.pending_delivery_observations.is_empty() {
            Some(DeliveryRefusal::NestedWorkFailedOrIncomplete)
        } else if !metrics.pending_calls.is_empty() {
            // An admitted call whose script-side wait ended (deadline or
            // cancellation) may still be settling. The script finishing is
            // not that call's outcome, so its effects are still unknown.
            Some(DeliveryRefusal::NestedWorkUnsettled)
        } else if metrics.first_required_terminal.is_some() {
            Some(DeliveryRefusal::RequiredToolFailed)
        } else {
            None
        };
        let primary = refusal.map(|category| serde_json::json!({"category":category}))
            .or(command_refusal)
            .or_else(|| metrics.output_budget.is_some_and(|budget| budget < limit)
                .then(|| serde_json::json!({"category":DeliveryRefusal::OutputBudgetChanged})));

        let obligations = || {
            admission.turn_cells(&turn.sub_id)
                .flat_map(|metrics| metrics.delivery_recovery.iter())
                .chain(
                    admission.closed_recovery.get(&turn.sub_id).into_iter().flatten()
                        .flat_map(|cell| cell.iter()),
                )
        };
        let recovery = (primary.is_none() && obligations().any(|(_, coverage)| !coverage.recovered()))
            .then(|| delivery_recovery_refusal(obligations()));
        let review = review.transpose();
        if refusal != Some(DeliveryRefusal::TurnChanged)
            && let Err(gap) = review
        {
            let prior = primary.or(recovery).or_else(|| {
                delivery.and_then(Result::err).filter(|error| {
                    super::receipt_status(&error["category"]) != Some(DeliveryRefusal::EmptyOutput)
                })
            });
            return Err(admission.review_gap_refusal(&turn.sub_id, gap, prior));
        }
        if let Some(refusal) = primary {
            return Err(refusal);
        }
        let Some(mut delivery) = delivery else {
            return Ok(None);
        };
        if let Ok(answer) = &mut delivery {
            answer.review = review.as_ref().ok().cloned().flatten();
        }
        let retained_answers = &mut admission.retained_answers;
        let stale = delivery.is_err() && retained_answers.get(&turn.sub_id).is_some_and(|retained| {
            let same_review = match (&retained.delivery.review, review.as_ref().ok().and_then(Option::as_ref)) {
                (None, None) => true,
                (Some(old), Some(current)) => old.matches(current),
                _ => false,
            };
            !same_review || retained.schema != intent.schema || retained.input_activity.has_changed().unwrap_or(true)
        });
        if stale {
            retained_answers.remove(&turn.sub_id);
        }
        if let Some(mut refusal) = recovery {
            if let Ok(delivery) = delivery {
                retained_answers.insert(
                    turn.sub_id.clone(),
                    RetainedDeliveryAnswer {
                        delivery,
                        schema: intent.schema.clone(),
                        input_activity: intent.input_activity,
                    },
                );
            }
            if stale {
                refusal["retained_answer"] = "discarded as stale; recover the evidence and print a new answer.".into();
            } else if retained_answers.contains_key(&turn.sub_id) {
                refusal["retained_answer"] = "kept; once recovered, a deliver cell that prints nothing delivers it unchanged. Print a new answer instead if the recovered evidence changes it.".into();
            }
            return Err(refusal);
        }
        let mut refusal = match delivery {
            Ok(delivery) => {
                retained_answers.remove(&turn.sub_id);
                return Ok(Some(delivery));
            }
            Err(refusal) => refusal,
        };
        let empty_retry = super::receipt_status(&refusal["category"]) == Some(DeliveryRefusal::EmptyOutput);
        if stale {
            return if empty_retry {
                Err(serde_json::json!({"category":DeliveryRefusal::RetainedAnswerStale,
                    "reason":"input, candidate, review scope or output schema changed after the refusal; print the answer"}))
            } else {
                Err(refusal)
            };
        }
        let Some(retained) = retained_answers.get(&turn.sub_id) else {
            return Err(refusal);
        };
        if !empty_retry {
            // Refuse invalid replacement output without consuming the prior answer.
            refusal["retained_answer"] = "kept".into();
            return Err(refusal);
        }
        let required_tokens = retained.delivery.text_tokens;
        if required_tokens > limit {
            // A smaller retry budget does not invalidate an otherwise fresh
            // answer. Keep it for another empty retry with an adequate budget.
            return Err(serde_json::json!({"category":DeliveryRefusal::OutputBudget, "limit":limit,
                "required_tokens":required_tokens, "retained_answer":"kept"}));
        }
        Ok(retained_answers.remove(&turn.sub_id).map(|retained| retained.delivery))
    }
}

// These checks apply only to native write_stdin, never to a script-provided
// status object, another tool's success, or a replay of stdin.
fn passive_delivery_args(
    tool: &ToolName,
    payload: &ToolPayload,
) -> Option<(JsonValue, codex_code_mode::interaction::InteractionIntent)> {
    if tool != &ToolName::plain("write_stdin") {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else { return None };
    let args: JsonValue = serde_json::from_str(arguments).ok()?;
    let intent = codex_code_mode::interaction::ordinary_interaction(&args)?;
    intent.passive.then_some((args, intent))
}

pub(super) fn cancelled_passive_delivery_wait(
    tool: &ToolName,
    payload: &ToolPayload,
    failure: &codex_protocol::tool_failure::ToolFailure,
) -> Option<DeliveryObservation> {
    use codex_protocol::tool_failure::{ToolEffectsState, ToolFailureCode};
    let (args, intent) = passive_delivery_args(tool, payload)?;
    if failure.code != ToolFailureCode::Cancelled
        || failure.effects == ToolEffectsState::Reported
        || !intent.waits_for_output()
    {
        return None;
    }
    let [operation] = failure.live_operations.as_slice() else { return None };
    let interaction = operation.process_interaction_arguments()?;
    if interaction["chars"] != "" {
        return None;
    }
    let handle = crate::tools::operation_history::process_handle(&args)?;
    (crate::tools::operation_history::process_handle(interaction) == Some(handle))
        .then_some(DeliveryObservation::CancelledPassiveWait(handle))
}

pub(super) fn collected_delivery_streams(
    tool: &ToolName,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<DeliveryObservation> {
    let (args, _) = passive_delivery_args(tool, payload)?;
    let handle = crate::tools::operation_history::process_handle(&args)?;
    // A retired owner always omits the combined display. Only the native
    // ledger can instead supply exact cumulative streams for this incarnation.
    let ledger_streams = result["completion_recovered"] == true
        && result["completion_provenance"]["source"] == "command_execution_ledger"
        && result["polled_session_id"] == handle.0
        && result["incarnation"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()) == Some(handle.1)
        && result["output_drained"] == true
        && result["stream_chunks_complete"] == true;
    if args["recover_streams"] != true
        || !CommandOutcome::from_receipt(result).settled_success()
        || result["exit_code"] != 0
        || (result["output_reduced"] == true && !ledger_streams)
        || result["streams_complete"] != true
        || !result["stdout"].is_string()
        || !result["stderr"].is_string()
    {
        return None;
    }
    Some(DeliveryObservation::CollectedTerminalStreams(handle))
}
