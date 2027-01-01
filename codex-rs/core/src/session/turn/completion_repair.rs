//! Owns whether a refused final answer earns one more generation.

use std::sync::Arc;
use std::time::Duration;

pub(in crate::session::turn) mod open_work;
pub(super) use open_work::OpenWorkRepair;

use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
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
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::multi_agents_v2::settle_owed_report;
use crate::turn_timing::ContinuationCause;
use tokio_util::sync::CancellationToken;

use super::answer_check;
use super::answer_check::AnswerWaitsFor;
use super::answer_delivery::MISSING_ANSWER_REPAIR_DIRECTIVE;
use super::completion::CompletionStopHookReport;
use super::completion::RESULT_MISSES_EDITS;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::admit_follow_up;
use super::loop_state::TurnLoopState;
use super::request_context::record_developer_steering;

// The first words name the notice in recorded sessions.
const ANSWER_DEFERRED: &str = "Final answer deferred: a check you started has no result yet";
const COLLECT_PENDING_CHECK: &str = concat!(
    "Collect its result with the listed live_operations call, arguments unchanged. ",
    "Do not start a check again while it may still run. If its result cannot be recovered, run it again or say that it has no result.",
);
const INSPECT_UNAVAILABLE_CHECK: &str = "For an unavailable session, make its read-only inspect_owner call and resume only a handle that it returns.";
const CHECK_ENDED_AFTER_DRAFT: &str = concat!(
    "A check ended after this draft. Its result is in the background_completion above. ",
    "Take it into account and answer again. It need not run again unless its inputs changed.",
);

const RETURN_CORRECTED_JSON: &str = concat!(
    "For this delivery-only attempt, return only the corrected JSON. Keep the schema's types and constraints; do not coerce values. ",
    "A corrected answer does not complete unfinished work or verification.",
);

fn rejected_completion_result(defer_pending_input: bool) -> TurnTaskResult {
    TurnTaskResult {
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

/// A check in watch mode never ends, so the answer does not wait for one any longer than this.
const LONGEST_CHECK_WAIT: Duration = Duration::from_secs(30 * 60);
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// Waits until the running checks have ended, or until new input reopens the turn anyway.
async fn wait_for_running_checks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_execution: &TurnExecutionControl,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    turn_context.extension_data.insert(AnswerWaitsFor(turn_execution.running_check_names().join("; ")));
    let ids = turn_execution.running_check_ids();
    let deadline = tokio::time::Instant::now() + LONGEST_CHECK_WAIT;
    // Two looks after the last exit let the output drain that the result carries.
    let mut looks_after_exit = 0;
    while looks_after_exit < 2
        && tokio::time::Instant::now() < deadline
        && !sess.input_queue.has_pending_input(&sess.active_turn).await
    {
        if !sess.services.unified_exec_manager.any_running(&ids).await {
            looks_after_exit += 1;
        }
        tokio::time::sleep(LOOK_AGAIN).or_cancel(cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
    }
    turn_context.extension_data.remove::<AnswerWaitsFor>();
    Ok(())
}

/// Whether an already launched check still owes its result to the answer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn recover_pending_validation(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    settled_state: &SamplingRequestSettledState,
    cancellation_token: &CancellationToken,
) -> CodexResult<AnswerRepair> {
    // A process can exit independently of the final response. Consume its
    // owner receipt before treating it as live debt; never relaunch here.
    let mut check_ended = false;
    let mut waited = false;
    loop {
        // One sweep collects a limited number of results.
        loop {
            let running = turn_execution.running_check_ids();
            let receipts = super::background_completions::collect_ready_commands_before_history(
                sess, turn_context, running.clone(),
            ).await?;
            if turn_execution.settle_pre_capture_commands(&receipts) {
                turn_diff_tracker.lock().await.settle_edit_audit(true);
            }
            if turn_execution.running_check_ids().len() == running.len() {
                break;
            }
            check_ended = true;
        }
        // The answer could only promise a result that comes by itself in a moment.
        if waited
            || !allows_ordinary_final_reconciliation()
            || state.generation_budget_error_reported
            || turn_context.post_tool_stop_reason.get().is_some()
            || turn_execution.running_check_ids().iter().all(|id| state.nudged_checks.contains(id))
        {
            break;
        }
        wait_for_running_checks(sess, turn_context, turn_execution, cancellation_token).await?;
        waited = true;
    }
    // Terminal budgets, user Stop, and sealed receipts keep their authority.
    let ordinary_final_reconciliation = allows_ordinary_final_reconciliation();
    let recover_pending_validation = ordinary_final_reconciliation
        && (check_ended || turn_execution.has_running_checks())
        && !sess.input_queue.has_pending_input(&sess.active_turn).await
        && turn_context.post_tool_stop_reason.get().is_none()
        && !state.generation_budget_error_reported;
    // One nudge per proven launch, not per final, check name or turn.
    // An unfinished poll does not mint a new launch or authorize a replay.
    if recover_pending_validation {
        let running = turn_execution.running_check_ids();
        let unnudged = running.iter().any(|id| !state.nudged_checks.contains(id));
        if !check_ended && !unnudged {
            return Ok(AnswerRepair::Proceed);
        }
        let mut notices = Vec::new();
        if check_ended {
            notices.push(CHECK_ENDED_AFTER_DRAFT.to_owned());
        }
        if !running.is_empty() {
            notices.push(pending_validation_notice(sess, turn_execution).await);
        }
        record_developer_steering(
            sess, turn_context, "final_answer_deferred", answer_check::sent_back(notices.join("\n")),
        ).await?;
        answer_check::tell_refusal(sess, turn_context, answer_check::NEEDS_CHECK_RESULT).await;
        state.nudged_checks.extend(running);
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

async fn pending_validation_notice(session: &Session, execution: &TurnExecutionControl) -> String {
    let owner = &session.services.unified_exec_manager;
    let mut live_operations = Vec::new();
    let mut unavailable_sessions = Vec::new();
    for id in execution.running_check_ids() {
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
    let names = execution.running_check_names().join("; ");
    let mut notice = format!("{ANSWER_DEFERRED}: {names}. {COLLECT_PENDING_CHECK}");
    let mut routes = serde_json::json!({ "live_operations": live_operations });
    if !unavailable_sessions.is_empty() {
        notice = format!("{notice} {INSPECT_UNAVAILABLE_CHECK}");
        routes["unavailable_sessions"] = unavailable_sessions.into();
    }
    format!("{notice}\n{routes}")
}

/// Whether an answer that violates the requested output schema earns another repair.
async fn repair_rejected_schema(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    candidate: &Option<SurfacedToolResult>,
    turn_execution: &TurnExecutionControl,
    logical_generation_budget: &mut LogicalGenerationBudget,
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
            if turn_context.claim_final_response_repair(&validation) {
                logical_generation_budget.grant_repair();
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

const MISSING_ANSWER_OPEN_WORK: &str =
    "The response ended without a completed final answer, and the listed plan obligations are open.";
const DEFERRED_ANSWER_OPEN_WORK: &str = "Final answer deferred: declared work is still open.";
const DEFERRED_ANSWER_OLD_CHECK: &str = "Final answer deferred: a check in it is older than the work. Run it again if the answer depends on it, then answer.";
/// Behind a request for a run.
const OPEN_WORK_AS_WELL: &str = "Declared work is still open as well.";

/// Whether a turn that ended without an answer earns its single repair.
#[allow(clippy::too_many_arguments)]
pub(super) async fn repair_answer(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    candidate: &Option<SurfacedToolResult>,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &mut LogicalGenerationBudget,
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
        && open_plan.is_some_and(|plan| state.open_work_repair.admit(plan));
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
        if !state.output_state.missing_answer_repair_attempted {
            state.output_state.missing_answer_repair_attempted = true;
            logical_generation_budget.grant_repair();
            let repair_revision = turn_diff_tracker.lock().await.current_mutation_revision();
            let repair = GenerationRequestDisposition::repair(
                turn_execution,
                repair_revision,
                settled_state.tool_exposure_revision,
            );
            let (repair, directive) = if let Some(plan) = open_plan.filter(|_| resume_open_work) {
                (repair, open_work::notice(sess, plan, MISSING_ANSWER_OPEN_WORK).await)
            } else {
                let repair = repair.require_terminal_completion();
                state.missing_answer_terminal_repair_revision =
                    Some(repair.relevant_state_fingerprint.clone());
                (repair, MISSING_ANSWER_REPAIR_DIRECTIVE.to_owned())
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
    step_context: &Arc<StepContext>,
    cancellation_token: &CancellationToken,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &mut LogicalGenerationBudget,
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
            [state.completion_evidence.clone(), crate::tools::runs::last_passed(sess).await],
        );
        if state.seen_stop_repairs.contains(&repair) {
            emit_status_affecting_turn_error(
                sess.as_ref(), turn_context.as_ref(), "stop_hook_repeated",
                "Stop hook repeated the same blocking feedback without changed state or evidence after a repair attempt.",
            ).await;
            return Ok(StopHookRepair::Rejected(rejected_completion_result(state.defer_pending_input)));
        }
        state.seen_stop_repairs.push(repair);
        if !state.stop_hook_active {
            logical_generation_budget.grant_repair();
        }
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
    // A worker's answer closes nothing for its root. New input reopens the turn instead.
    if !ordinary_root && !authored_receipt_sealed() && !sess.input_queue.has_pending_input(&sess.active_turn).await {
        let may_ask = !state.generation_budget_error_reported
            && turn_context.post_tool_stop_reason.get().is_none();
        let request = Box::pin(settle_owed_report(
            sess, step_context, turn_diff_tracker, cancellation_token, may_ask,
        )).or_cancel(cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?;
        if let Some(request) = request {
            record_developer_steering(sess, turn_context, "worker_report", request).await?;
            state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
            state.surfaced_result = None;
            request_repair_generation(state, None);
            return Ok(StopHookRepair::Repair);
        }
    }
    if authored_receipt_sealed() {
        return Ok(StopHookRepair::Proceed);
    }
    // Ask for the missing run once. An answer after that is delivered. Its gap is
    // already on record, and losing finished work would not close it.
    let gap = state.runtime_gap.take()
        .filter(|gap| gap.holds_answer(turn_context) && turn_context.post_tool_stop_reason.get().is_none());
    // An unrelated question does not wait for the open plan. The assessment keeps that
    // work on record, and the turn that continues it is asked.
    let open_plan = turn_execution.actionable_plan().filter(|_| {
        ordinary_root && allows_ordinary_final_reconciliation() && !state.generation_budget_error_reported
    });
    let asks_for_plan = match open_plan {
        Some(plan) => !crate::session::candidate::is_beside(sess, turn_context).await
            && !sess.input_queue.has_pending_input(&sess.active_turn).await
            && !sess.can_only_report(plan).await
            && state.open_work_repair.admit(plan),
        None => false,
    };
    let open_plan = open_plan.filter(|_| asks_for_plan);
    let missed_edits = std::mem::take(&mut state.missed_edits);
    let asks_for_run = gap.is_some();
    let left_by_workers = if ordinary_root && allows_ordinary_final_reconciliation()
        && !state.generation_budget_error_reported
        && turn_context.post_tool_stop_reason.get().is_none()
        && !sess.input_queue.has_pending_input(&sess.active_turn).await
    {
        sess.unanswered_remainders(&state.output_state.answer_text().unwrap_or_default())
    } else {
        None
    };
    // One request names everything that is open.
    let (kind, reason, mut notice, disposition) = match (gap, open_plan) {
        (Some(gap), plan) => {
            let mut request = gap.ask(sess, turn_context).await;
            if let Some(plan) = plan {
                request = format!("{request}\n{}", open_work::notice(sess, plan, OPEN_WORK_AS_WELL).await);
            }
            ("runtime_verification", answer_check::NEEDS_RUN, request, None)
        }
        (None, Some(plan)) => (
            "open_work_repair",
            answer_check::NEEDS_OPEN_WORK,
            open_work::notice(sess, plan, DEFERRED_ANSWER_OPEN_WORK).await,
            Some(GenerationRequestDisposition::repair(
                turn_execution,
                settled_state.mutation_revision,
                settled_state.tool_exposure_revision,
            )),
        ),
        // A result that a tool hands over as the answer skips the notice of the next request.
        (None, None) if !missed_edits.is_empty() => (
            "check_missed_edits",
            answer_check::NEEDS_CURRENT_CHECK,
            DEFERRED_ANSWER_OLD_CHECK.to_owned(),
            None,
        ),
        (None, None) => match &left_by_workers {
            Some(_) => ("worker_remainder", answer_check::NEEDS_OPEN_WORK, String::new(), None),
            None => return Ok(StopHookRepair::Proceed),
        },
    };
    if let Some(left) = left_by_workers {
        notice = if notice.is_empty() { left } else { format!("{notice}\n{left}") };
    }
    if !missed_edits.is_empty() {
        notice = format!("{notice}\n{RESULT_MISSES_EDITS} {}", serde_json::Value::from(missed_edits));
    }
    // A failure alone costs no request: it can be intended. The request for a run names it.
    if let Some(failed_runs) = state.failed_runs.take().filter(|_| !asks_for_run) {
        notice = format!("{notice}\n{failed_runs}");
    }
    if let Some(failed_checks) = turn_execution.failed_checks_note(sess, turn_context).await {
        notice = format!("{notice}\n{failed_checks}");
    }
    record_developer_steering(sess, turn_context, kind, answer_check::sent_back(notice)).await?;
    answer_check::tell_refusal(sess, turn_context, reason).await;
    state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
    state.surfaced_result = None;
    request_repair_generation(state, disposition);
    Ok(StopHookRepair::Repair)
}
