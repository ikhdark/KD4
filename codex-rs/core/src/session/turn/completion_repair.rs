//! Owns whether a refused final answer earns one more generation.

use std::sync::Arc;

use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SurfacedToolResult;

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

use super::answer_delivery::MISSING_ANSWER_REPAIR_DIRECTIVE;
use super::completion::CompletionStopHookReport;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::admit_regular_follow_up;
use super::loop_state::TurnLoopState;
use super::request_context::record_developer_steering;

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
    turn_execution: &TurnExecutionControl,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
) -> CodexResult<AnswerRepair> {
    // Terminal budgets, user Stop, and sealed receipts keep their authority.
    let ordinary_final_reconciliation = allows_ordinary_final_reconciliation();
    let recover_pending_validation = ordinary_root
        && ordinary_final_reconciliation
        && !state.validation_stop_recovery_attempted
        && turn_execution.has_pending_validation_for_stop()
        && turn_context.extension_data
            .get::<crate::output_item_completion::DeferredFinalOutput>()
            .is_some()
        && !state.generation_budget_error_reported
        && logical_generation_budget.can_admit(/*terminal_requested*/ false);
    // One bounded opportunity to collect an already launched validation
    // through its owner. Capture loss and terminal failures do not earn a
    // new check, and the hook has not run yet. A pending check
    // tracked by this completion owner does not become optional at
    // the generation limit.
    if recover_pending_validation {
        state.validation_stop_recovery_attempted = true;
        record_developer_steering(
            sess,
            turn_context,
            "final_answer_deferred",
            concat!(
                "Final answer deferred: a validation check already launched in this turn has no terminal result. ",
                "Collect the exact existing operation through its owner using the retained launch receipt. ",
                "Do not launch or replay the check. ",
                "If the owner cannot deliver a terminal result, report the pending validation honestly.",
            ).to_string(),
        ).await?;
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

/// Whether an answer that violates the requested output schema earns its single repair.
pub(super) async fn repair_rejected_schema(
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
                        concat!(
                            "Final response validation failed: {}\n",
                            "Repair the final JSON to satisfy the explicitly requested output schema. ",
                            "Preserve its types and constraints; do not coerce values or replay tools. ",
                            "Return only the corrected final JSON. ",
                            "This is the single tool-free final-schema repair attempt; another failure ends this turn with a recoverable validation error.",
                        ),
                        validation,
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

/// Whether a turn that ended without an answer earns its single repair.
#[allow(clippy::too_many_arguments)]
pub(super) async fn repair_missing_answer(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    candidate: &Option<SurfacedToolResult>,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
) -> CodexResult<MissingAnswerRepair> {
    // Repair delivery before running potentially effectful completion
    // hooks. Missing prose must not trigger an effectful hook.
    if candidate.is_none()
        && !state.output_state.has_answer()
        && !state.generation_budget_error_reported
    {
        if !state.output_state.missing_answer_repair_attempted
            && admit_regular_follow_up(
                sess.as_ref(),
                turn_context.as_ref(),
                logical_generation_budget,
                &mut state.generation_budget_error_reported,
            )
            .await
        {
            state.output_state.missing_answer_repair_attempted = true;
            let repair_revision = turn_diff_tracker.lock().await.current_mutation_revision();
            // Missing delivery grants one tool-free answer, not a
            // new implementation or validation attempt.
            record_developer_steering(
                sess,
                turn_context,
                "missing_answer_repair",
                MISSING_ANSWER_REPAIR_DIRECTIVE.to_string(),
            ).await?;
            let repair = GenerationRequestDisposition::repair(
                turn_execution,
                repair_revision,
                settled_state.tool_exposure_revision,
            ).require_terminal_completion();
            state.missing_answer_terminal_repair_revision =
                Some(repair.relevant_state_fingerprint.clone());
            request_repair_generation(state, Some(repair));
            return Ok(MissingAnswerRepair::Repair);
        }
        // A budget refusal was just reported as the terminal
        // cause; no repair was attempted to report on.
        if !state.generation_budget_error_reported {
            emit_status_affecting_turn_error(
                sess.as_ref(),
                turn_context.as_ref(),
                "no_final_answer",
                "The model stopped without delivering a final answer after the bounded answer-repair attempt.",
            ).await;
        }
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
        if admit_regular_follow_up(
            sess.as_ref(),
            turn_context.as_ref(),
            logical_generation_budget,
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
    Ok(StopHookRepair::Proceed)
}
