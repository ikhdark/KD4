//! Owns whether a refused final answer earns one more generation.

use std::sync::Arc;

pub(in crate::session::turn) mod open_work;
pub(super) use open_work::OpenWorkRepair;

use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::tool_failure::ToolOperationHandle;

use crate::tasks::TurnTaskResult;
use crate::hook_runtime::emit_hook_stop_reason;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::TurnExecutionControl;
use crate::session::turn_failure::emit_status_affecting_turn_error;
use crate::tools::context::SharedTurnDiffTracker;
use crate::turn_timing::ContinuationCause;

use super::answer_delivery::missing_answer_repair_directive;
use super::completion::CompletionStopHookReport;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::admit_follow_up;
use super::loop_state::TurnLoopState;
use super::request_context::record_developer_steering;

// The first words name the notice in recorded sessions.
const ANSWER_DEFERRED: &str = "Final answer deferred: a check you started has no result yet";
const COLLECT_PENDING_CHECK: &str = concat!(
    "Pass each listed live_operations entry's arguments unchanged to its tool. ",
    "For every unavailable session, use its read-only inspect_owner route; resume only an owner-issued handle if one is returned. ",
    "If no owner handle or terminal receipt can be recovered, keep the check unresolved. Do not relaunch.",
);
const VALIDATION_SETTLED_AFTER_DRAFT: &str = concat!(
    "A check settled after this draft. ",
    "Use the exact recorded terminal call and any retained output selector, or inspect the original session's owner records. ",
    "A validation_receipt_id appears only when the owner admitted one; settlement, a process exit, and an output reference do not by themselves prove success or supply missing proof. ",
    "Do not restart the check.",
);
const VALIDATION_STILL_PENDING: &str = "Completion withheld: an already-started validation has no terminal receipt";

const RETURN_CORRECTED_JSON: &str = concat!(
    "For this delivery-only attempt, return only the corrected JSON. Keep the schema's types and constraints; do not coerce values. ",
    "A corrected answer does not complete unfinished work or verification.",
);

fn rejected_completion_result(defer_pending_input: bool) -> TurnTaskResult {
    TurnTaskResult {
        stop_cause: None,
        last_agent_message: None,
        accepted_final_message: None,
        // Rejected output remains in tool/history evidence, not accepted output.
        surfaced_result: None,
        reconciled_final_epoch: None,
        completion_assessment: None,
        required_tool_terminal: None,
        defer_pending_input,
    }
}

pub(super) enum AnswerRepair {
    Repair,
    Proceed,
}

/// Every refused answer owes its next generation to the same cause. `None`
/// leaves the request to be chosen from that cause.
fn request_repair_generation(
    state: &mut TurnLoopState,
    request: Option<GenerationRequestDisposition>,
) {
    state.pending_generation_request = request;
    state.pending_continuation_cause = Some(ContinuationCause::StopHook);
}

/// Whether an already launched check still owes its result to the answer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn recover_pending_validation(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    ordinary_root: bool,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
) -> CodexResult<AnswerRepair> {
    // A process can exit independently of the final response. Consume its
    // owner receipt before treating it as live debt; never relaunch or wait here.
    let mut settled_receipts = std::collections::BTreeMap::new();
    if ordinary_root && turn_execution.has_pending_validation_for_stop() {
        loop {
            let pending = turn_execution.pending_validation_process_ids();
            let receipts = super::background_completions::collect_ready_commands_before_history(
                sess, turn_context, pending.clone(),
            ).await?;
            if turn_execution.settle_pre_capture_commands(&receipts) {
                turn_diff_tracker.lock().await.settle_edit_audit(true);
            }
            let remaining = turn_execution.pending_validation_process_ids();
            if remaining.len() >= pending.len() {
                break;
            }
            for id in pending.into_iter().filter(|id| !remaining.contains(id)) {
                let receipt = receipts.iter().find_map(|(session, receipt)| (*session == id).then_some(receipt));
                settled_receipts.insert(id, settled_validation_route(id, receipt));
            }
            if remaining.is_empty() {
                break;
            }
        }
    }
    // Terminal budgets, user Stop, and sealed receipts keep their authority.
    let ordinary_final_reconciliation = allows_ordinary_final_reconciliation();
    let recover_pending_validation = ordinary_root
        && ordinary_final_reconciliation
        && (!settled_receipts.is_empty() || turn_execution.has_pending_validation_for_stop())
        && !sess.input_queue.has_pending_input(&sess.active_turn).await
        && turn_context.extension_data
            .get::<crate::output_item_completion::DeferredFinalOutput>()
            .is_some()
        && !state.generation_budget_error_reported
        && logical_generation_budget.can_admit(/*terminal_requested*/ false);
    // One nudge per proven launch, not per final, check name or turn.
    // An unfinished poll does not mint a new launch or authorize a replay.
    if recover_pending_validation {
        let launches = turn_execution.pending_validation_launches();
        let unnudged = launches.iter().any(|launch| !state.nudged_validations.contains(launch));
        if settled_receipts.is_empty() && !unnudged {
            return Ok(AnswerRepair::Proceed);
        }
        let mut notices = Vec::new();
        if !settled_receipts.is_empty() {
            let locators = serde_json::json!({
                "settled": settled_receipts.into_values().collect::<Vec<_>>(),
            });
            notices.push(format!("{VALIDATION_SETTLED_AFTER_DRAFT}\n{locators}"));
        }
        if !launches.is_empty() {
            notices.push(pending_validation_notice(sess, turn_execution, ANSWER_DEFERRED).await);
        }
        record_developer_steering(sess, turn_context, "final_answer_deferred", notices.join("\n")).await?;
        state.nudged_validations.extend(launches);
        state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
        request_repair_generation(state, Some(GenerationRequestDisposition::repair(
            turn_execution,
            settled_state.mutation_revision,
            settled_state.tool_exposure_revision,
        )));
        return Ok(AnswerRepair::Repair);
    }
    Ok(AnswerRepair::Proceed)
}

fn settled_validation_route(
    id: u32,
    receipt: Option<&crate::tools::context::ExecCommandToolOutput>,
) -> serde_json::Value {
    use serde_json::json;
    let mut route = json!({
        "session_id": id,
        "inspect_owner": crate::session::resume_inventory::inspection(json!({"session_id": id})),
    });
    if let Some(receipt) = receipt {
        if !receipt.event_call_id.is_empty() {
            route["call_id"] = json!(receipt.event_call_id);
        }
        if let Some(id) = &receipt.validation_receipt_id {
            route["validation_receipt_id"] = json!(id);
        }
        let output = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
            receipt.raw_output_artifact.as_ref(),
        );
        if output["retrieval_availability"] == codex_tool_artifacts::RetrievalAvailability::Available.as_str()
            && output["retained_bytes"].as_u64().is_some_and(|bytes| bytes > 0)
            && let Some(recovery) = output.get("recovery")
        {
            route["retained_output"] = recovery.clone();
        }
    }
    route
}

async fn pending_validation_notice(
    session: &Session,
    execution: &TurnExecutionControl,
    heading: &str,
) -> String {
    let owner = &session.services.unified_exec_manager;
    let mut live_operations = Vec::new();
    let mut unavailable_sessions = Vec::new();
    for id in execution.pending_validation_process_ids() {
        // IDs are never reissued by this owner. Its issued incarnation also
        // addresses a retained terminal receipt if the process exits meanwhile.
        if let Some(incarnation) = owner.receipt_incarnation(id).await {
            live_operations.push(ToolOperationHandle::process_collection(id, incarnation));
        } else {
            unavailable_sessions.push(serde_json::json!({
                "session_id": id,
                "inspect_owner": crate::session::resume_inventory::inspection(serde_json::json!({"session_id": id})),
            }));
        }
    }
    let routes = serde_json::json!({
        "live_operations": live_operations,
        "unavailable_sessions": unavailable_sessions,
    });
    format!("{heading}. {COLLECT_PENDING_CHECK}\n{routes}")
}

async fn reject_unfinished(
    state: &mut TurnLoopState,
    sess: &Session,
    turn: &TurnContext,
    code: &'static str,
    reason: String,
) -> StopHookRepair {
    state.output_state.discard_held_answer(turn, &mut state.last_agent_message);
    state.surfaced_result = None;
    emit_status_affecting_turn_error(sess, turn, code, reason).await;
    let mut result = rejected_completion_result(state.defer_pending_input);
    result.completion_assessment = state.completion_assessment.take();
    StopHookRepair::Rejected(result)
}

/// Whether an answer that violates the requested output schema earns its single repair.
async fn repair_rejected_schema(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    candidate: &Option<SurfacedToolResult>,
    turn_execution: &TurnExecutionControl,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
) -> CodexResult<AnswerRepair> {
    // The structured-output owner gates every final before
    // effectful completion hooks. Repair only the answer;
    // never replay tools or silently coerce a candidate.
    if let Some(schema) = turn_context.final_output_json_schema.as_ref() {
        let answer = candidate.as_ref()
            .and_then(|result| result.canonical_message.clone())
            .or_else(|| state.output_state.answer_text());
        if let Err(validation) = schema.validate_text(answer.as_deref()) {
            state.output_state.invalidate_for_repair();
            if logical_generation_budget.can_admit(true)
                && turn_context.claim_final_response_repair()
            {
                record_developer_steering(
                    sess,
                    turn_context,
                    "schema_repair",
                    format!(
                        "Final response validation failed: {validation}\n{RETURN_CORRECTED_JSON}",
                    ),
                ).await?;
                request_repair_generation(state, Some(GenerationRequestDisposition::repair(
                    turn_execution,
                    settled_state.mutation_revision,
                    settled_state.tool_exposure_revision,
                ).require_terminal_completion()));
                return Ok(AnswerRepair::Repair);
            }
            return Err(turn_context.final_response_validation_error(validation));
        }
    }
    Ok(AnswerRepair::Proceed)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum MissingAnswerRepair {
    Repair,
    Rejected(TurnTaskResult),
    Proceed,
}

const MISSING_ANSWER_OPEN_WORK: &str = concat!(
    "The response ended without a completed final answer, and the listed plan obligations are open. ",
    "Reconcile the recorded work without replaying it and finish the remaining authorized work. ",
    "In the final answer, distinguish completed work from genuine blockers or verification gaps.",
);

/// Whether a turn that ended without an answer earns its single repair.
#[allow(clippy::too_many_arguments)]
pub(super) async fn repair_answer(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    candidate: &Option<SurfacedToolResult>,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
) -> CodexResult<MissingAnswerRepair> {
    // Missing output with known open work gets an ordinary repair even
    // when the final is structured. Otherwise the schema owner runs first
    // and its delivery-only repair keeps all existing completion fences.
    let missing_answer = candidate.is_none() && !state.output_state.has_answer();
    let open_plan = turn_execution.unresolved_plan();
    let resume_open_work = missing_answer
        && !state.output_state.missing_answer_repair_attempted
        && !state.generation_budget_error_reported
        && allows_ordinary_final_reconciliation()
        && turn_context.post_tool_stop_reason.get().is_none()
        && logical_generation_budget.has_regular_generation_capacity()
        && open_plan.is_some_and(|plan| {
            plan.completion_work_ids().next().is_none() || state.open_work_repair.admit(plan)
        });
    if !resume_open_work
        && let AnswerRepair::Repair = repair_rejected_schema(
            state,
            sess,
            turn_context,
            candidate,
            turn_execution,
            logical_generation_budget,
            settled_state,
        )
        .await?
    {
        return Ok(MissingAnswerRepair::Repair);
    }

    // No missing output may reach effectful completion hooks.
    if missing_answer && !state.generation_budget_error_reported {
        if !state.output_state.missing_answer_repair_attempted
            && logical_generation_budget.can_admit(!resume_open_work)
        {
            state.output_state.missing_answer_repair_attempted = true;
            let repair_revision = turn_diff_tracker.lock().await.current_mutation_revision();
            let repair = GenerationRequestDisposition::repair(
                turn_execution,
                repair_revision,
                settled_state.tool_exposure_revision,
            );
            let (repair, directive) = if let Some(plan) = open_plan.filter(|_| resume_open_work) {
                let obligations = sess.open_work_repair(plan).await;
                (repair, format!("{MISSING_ANSWER_OPEN_WORK}\n{obligations}"))
            } else {
                let repair = repair.require_terminal_completion();
                state.missing_answer_terminal_repair_revision =
                    Some(repair.relevant_state_fingerprint.clone());
                (repair, missing_answer_repair_directive(turn_context))
            };
            record_developer_steering(
                sess,
                turn_context,
                "missing_answer_repair",
                directive,
            ).await?;
            request_repair_generation(state, Some(repair));
            return Ok(MissingAnswerRepair::Repair);
        }
        emit_status_affecting_turn_error(
            sess.as_ref(),
            turn_context.as_ref(),
            "no_final_answer",
            "The model stopped without delivering a final answer after the bounded answer-repair attempt.",
        ).await;
        return Ok(MissingAnswerRepair::Rejected(rejected_completion_result(state.defer_pending_input)));
    }
    Ok(MissingAnswerRepair::Proceed)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum StopHookRepair {
    Repair,
    Rejected(TurnTaskResult),
    EndTurn,
    Proceed,
}

/// Whether a Stop hook that blocked the answer buys another generation.
#[allow(clippy::too_many_arguments)]
pub(super) async fn repair_after_stop_hook(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completion_stop_report: CompletionStopHookReport,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &LogicalGenerationBudget,
    authored_receipt_sealed: impl Fn() -> bool,
    ordinary_root: bool,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
    settled_state: &SamplingRequestSettledState,
) -> CodexResult<StopHookRepair> {
    if let Some(hook_prompt_message) =
        completion_stop_report.continuation_prompt
    {
        let mut repair_state = settled_state.clone();
        let current_revision =
            turn_diff_tracker.lock().await.current_mutation_revision();
        if completion_stop_report
            .mutation_receipt
            .as_ref()
            .is_some_and(|receipt| {
                receipt.covers_only_hook_effect(
                    settled_state.mutation_revision,
                    current_revision,
                )
            })
        {
            state.stop_hook_bookkeeping_revisions =
                state.stop_hook_bookkeeping_revisions.saturating_add(1);
        }
        // A possible hook effect remains an unknown mutation for
        // validation. Its own accounting is not independent repair
        // progress, and cannot keep identical blocked answers alive.
        // Other mutations, new input, evidence and verdicts still
        // distinguish repairs. Repetition fails closed, never proves
        // the hook or its descendants harmless.
        repair_state.mutation_revision = current_revision
            .saturating_sub(state.stop_hook_bookkeeping_revisions);
        // The answer's wording is not part of the key: the first
        // block already bought the one repair that can fix answer
        // content. A reworded answer that draws the same feedback
        // against the same state and evidence is the repetition.
        let repair = (
            completion_stop_report
                .continuation_feedback
                .iter()
                .map(|feedback| {
                    crate::tools::context::normalize_observation_text(feedback)
                })
                .collect::<Vec<_>>(),
            turn_execution.settled_revision_key(&repair_state),
            state.completion_evidence.clone(),
        );
        if state.seen_stop_repairs.contains(&repair) {
            emit_status_affecting_turn_error(
                sess.as_ref(), turn_context.as_ref(), "stop_hook_repeated",
                "Stop hook repeated the same blocking feedback without changed state or evidence after a repair attempt.",
            ).await;
            return Ok(StopHookRepair::Rejected(rejected_completion_result(state.defer_pending_input)));
        }
        state.seen_stop_repairs.push(repair);
        if admit_follow_up(
            sess.as_ref(),
            turn_context.as_ref(),
            logical_generation_budget,
            // A sealed receipt turns the next request into a terminal one.
            /*terminal_requested*/ authored_receipt_sealed(),
            &mut state.generation_budget_error_reported,
        )
        .await
        {
            sess.record_response_item_and_emit_turn_item(
                turn_context,
                hook_prompt_message,
            )
            .await?;
            sess.note_steering(turn_context, "hook_prompt", "stop_hook").await;
            state.stop_hook_active = true;
            request_repair_generation(state, None);
            state.output_state.invalidate_for_repair();
            return Ok(StopHookRepair::Repair);
        }
    }
    if completion_stop_report.should_block {
        emit_status_affecting_turn_error(
            sess.as_ref(),
            turn_context.as_ref(),
            "stop_hook_blocked",
            "Stop hook blocked completion; no actionable repair could be admitted.",
        )
        .await;
        return Ok(StopHookRepair::Rejected(rejected_completion_result(state.defer_pending_input)));
    }
    if completion_stop_report.should_stop {
        state.last_agent_message = None;
        emit_hook_stop_reason(
            sess,
            turn_context,
            "Stop",
            completion_stop_report.stop_reason.as_deref(),
        )
        .await;
        return Ok(StopHookRepair::EndTurn);
    }
    if let Some(gap) = state.runtime_gap.take() {
        if !state.seen_runtime_repairs.iter().any(|seen| gap.same_debt(seen))
            && state.seen_runtime_repairs.last().is_none_or(|last| gap.progresses_from(last))
            && !authored_receipt_sealed()
            && logical_generation_budget.has_regular_generation_capacity()
            && turn_context.post_tool_stop_reason.get().is_none()
        {
            record_developer_steering(sess, turn_context, "runtime_verification", gap.message()).await?;
            state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
            state.surfaced_result = None;
            state.seen_runtime_repairs.push(gap);
            request_repair_generation(state, None);
            return Ok(StopHookRepair::Repair);
        }
        // A changed display or a reshuffled set of gaps is not verification.
        return Ok(reject_unfinished(
            state, sess, turn_context, "runtime_verification", gap.message(),
        ).await);
    }
    if ordinary_root && !authored_receipt_sealed()
        && (turn_execution.has_pending_validation_for_stop() || turn_execution.unresolved_plan().is_some())
        && !sess.input_queue.has_pending_input(&sess.active_turn).await
    {
        if turn_execution.has_pending_validation_for_stop() {
            return Ok(reject_unfinished(
                state, sess, turn_context, "validation_still_pending",
                pending_validation_notice(sess, turn_execution, VALIDATION_STILL_PENDING).await,
            ).await);
        }
        if allows_ordinary_final_reconciliation()
            && !state.generation_budget_error_reported
            && logical_generation_budget.has_regular_generation_capacity()
            && let Some(plan) = turn_execution.unresolved_plan()
            && state.open_work_repair.admit(plan)
        {
            record_developer_steering(sess, turn_context, "open_work_repair", open_work::notice(sess, plan).await).await?;
            state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
            state.surfaced_result = None;
            request_repair_generation(state, Some(GenerationRequestDisposition::repair(
                turn_execution,
                settled_state.mutation_revision,
                settled_state.tool_exposure_revision,
            )));
            return Ok(StopHookRepair::Repair);
        }
    }
    Ok(StopHookRepair::Proceed)
}
