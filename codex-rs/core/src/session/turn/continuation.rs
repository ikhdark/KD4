//! Decide how to continue one settled request. Execution control owns the evidence;
//! only the turn loop can admit another generation or publish a candidate.

use std::sync::Arc;

use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::TurnTimingProgressKind;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::AuthoritativeWaitResolution;
use crate::session::turn_execution::ContinuationDisposition;
use crate::session::turn_execution::ConvergenceGuardKind;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingConvergenceDecision;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::TurnExecutionControl;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::turn_timing::ContinuationCause;

use super::generation_budget::LogicalGenerationAdmission;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::generation_budget_blocks_follow_up;
use super::generation_budget::report_logical_generation_budget_exhausted;
use super::held_delivery::NativeDelivery;
use super::input::RecordedInputOutcome;
use super::loop_state::TurnLoopState;

pub(super) fn ordinary_continuation_cause(
    tool_result: bool,
    server_end_turn_false: bool,
    pending_input: bool,
) -> Option<ContinuationCause> {
    if tool_result {
        Some(ContinuationCause::ToolResult)
    } else if server_end_turn_false {
        Some(ContinuationCause::ServerEndTurnFalse)
    } else if pending_input {
        Some(ContinuationCause::PendingInput)
    } else {
        None
    }
}

struct SettledContinuation {
    needs_follow_up: bool,
    used_carried_delivery: bool,
    convergence_decision: Option<SamplingConvergenceDecision>,
    authoritative_wait_terminal_surface: Option<SurfacedToolResult>,
    next_generation_request: Option<GenerationRequestDisposition>,
}

fn settle_continuation(
    turn_context: &TurnContext,
    turn_execution: &mut TurnExecutionControl,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    ready_delivery: Option<NativeDelivery>,
    mut needs_follow_up: bool,
    has_pending_input: bool,
) -> SettledContinuation {
    let request_analysis = request_signals.analyze_settled_request();
    let used_carried_delivery = matches!(ready_delivery, Some(NativeDelivery::Carried(_)));
    let mut convergence_decision = match ready_delivery {
        Some(NativeDelivery::Current(result) | NativeDelivery::Carried(result)) => {
            Some(SamplingConvergenceDecision {
                continuation: ContinuationDisposition::SurfaceExistingResult,
                authoritative_wait: Some(AuthoritativeWaitResolution::Terminal(result)),
                ..Default::default()
            })
        }
        None if needs_follow_up && !has_pending_input => {
            Some(turn_execution.evaluate_convergence_with_analysis(
                request_baselines,
                &request_analysis,
                settled_state,
            ))
        }
        None => None,
    };
    let authoritative_wait_terminal_surface =
        convergence_decision.as_ref().and_then(|decision| {
            authoritative_wait_terminal_surface(
                decision,
                turn_context.final_output_json_schema.as_deref(),
                // Same ceiling chain as the exec cell budget: a message
                // that survived cell projection must not bounce to a
                // model re-emission turn here.
                codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL,
            )
        });
    if authoritative_wait_terminal_surface.is_none()
        && convergence_decision.as_ref().is_some_and(|decision| {
            decision.continuation == ContinuationDisposition::SurfaceExistingResult
        })
    {
        // The proposed receipt did not satisfy the final-output
        // contract. Continue normally; do not record it as delivered.
        convergence_decision = None;
    }
    if authoritative_wait_terminal_surface.is_some() {
        needs_follow_up = false;
    }
    let next_generation_request = needs_follow_up.then(|| {
        turn_execution.continuation_generation_request_with_analysis(
            request_baselines,
            &request_analysis,
            settled_state,
            has_pending_input,
        )
    });
    SettledContinuation {
        needs_follow_up,
        used_carried_delivery,
        convergence_decision,
        authoritative_wait_terminal_surface,
        next_generation_request,
    }
}

fn authoritative_wait_terminal_surface(
    decision: &SamplingConvergenceDecision,
    schema: Option<&crate::session::turn_context::PreparedOutputSchema>,
    token_limit: usize,
) -> Option<SurfacedToolResult> {
    if decision.continuation != ContinuationDisposition::SurfaceExistingResult {
        return None;
    }
    match &decision.authoritative_wait {
        Some(AuthoritativeWaitResolution::Terminal(result)) => {
            if let Some(message) = result.surfaceable_message.as_deref() {
                // A Code Mode result carries the native text charge. Counting
                // its rendered Markdown would charge admitted image URLs as text.
                let text_tokens = result.surfaceable_text_tokens.unwrap_or_else(|| {
                    codex_utils_output_truncation::model_token_count(message)
                });
                if message.trim().is_empty() || text_tokens > token_limit {
                    return None;
                }
                if let Some(schema) = schema
                    && !schema.is_valid_text(message)
                {
                    return None;
                }
            } else if schema.is_some() {
                return None;
            }
            Some(SurfacedToolResult {
                adapter: result.adapter.as_str().to_owned(),
                value: result.value.clone(),
                source_call_id: result.source_call_id.clone(),
                canonical_message: result.surfaceable_message.clone(),
            })
        }
        Some(AuthoritativeWaitResolution::Blocked(_)) | None => None,
    }
}

fn take_convergence_observation(
    decision: Option<&mut SamplingConvergenceDecision>,
) -> (bool, Option<String>, Option<ConvergenceGuardKind>) {
    decision
        .map(|decision| {
            (
                std::mem::take(&mut decision.proven_loop_activated),
                decision.directive.take(),
                decision.guard.take(),
            )
        })
        .unwrap_or_default()
}

pub(super) async fn record_convergence_decision(
    sess: &Session,
    turn_context: &TurnContext,
    turn_execution: &mut TurnExecutionControl,
    decision: Option<&mut SamplingConvergenceDecision>,
) -> std::io::Result<()> {
    let (proven_loop_activated, directive, guard) = take_convergence_observation(decision);
    if proven_loop_activated {
        turn_context
            .turn_timing_state
            .record_proven_loop_activation();
    }
    // Guards own their cadence (assessments and batching can re-arm,
    // wait advice is one-shot); text deduplication would hide due notices.
    // A proven-loop notice is already limited to one per relevant-state
    // epoch by the repeated-cycle owner; an authoritative wait starts a new
    // epoch, so its re-proven notice is delivered rather than deduplicated.
    if let Some(text) = directive
        && (guard.is_some() || proven_loop_activated || turn_execution.admit_directive(&text))
    {
        let kind = match guard {
            Some(guard) => guard.steering_kind(),
            None if proven_loop_activated => "loop_recovery",
            None => "owner_notice",
        };
        super::record_developer_steering(sess, turn_context, kind, text).await?;
        if let Some(guard) = guard {
            turn_execution.guard_notice_delivered(guard);
        }
        let counted = match guard {
            // The turn does progress; its steering record counts this notice.
            Some(ConvergenceGuardKind::StepReview) => return Ok(()),
            Some(ConvergenceGuardKind::ProgressAssessment) => {
                Some(codex_turn_timing::ConvergenceGuardNotice::ProgressAssessment)
            }
            Some(ConvergenceGuardKind::WaitAdvice) => {
                Some(codex_turn_timing::ConvergenceGuardNotice::WaitAdvice)
            }
            None => None,
        };
        turn_context
            .turn_timing_state
            .record_no_progress_directive();
        if let Some(notice) = counted {
            turn_context
                .turn_timing_state
                .record_convergence_guard_notice(notice);
        }
    }
    Ok(())
}

/// The request the next generation serves, and the answer-repair revision it consumed.
pub(super) fn choose_generation_request(
    state: &mut TurnLoopState,
    prebuilt_step_context: bool,
    recorded_input: &RecordedInputOutcome,
    request_baselines: &SamplingRequestBaselines,
    authored_receipt_sealed: impl Fn() -> bool,
) -> (GenerationRequestDisposition, Option<String>) {
    let mut generation_request = state.pending_generation_request.take().unwrap_or_else(|| {
        if prebuilt_step_context || recorded_input.instructions_changed {
            GenerationRequestDisposition::initial(request_baselines)
        } else {
            GenerationRequestDisposition::from_cause(state.pending_continuation_cause, request_baselines)
        }
    });
    let repair_revision = state.missing_answer_terminal_repair_revision.take();
    if let Some(repair_revision) = repair_revision.as_deref()
        && repair_revision != request_baselines.relevant_state_fingerprint()
    {
        // New input/effects reopen ordinary work, rather than carrying a
        // delivery-only fence into a different task state.
        generation_request.reopen_repair();
    }
    if matches!(
        state.pending_continuation_cause,
        Some(ContinuationCause::Compaction)
    ) {
        generation_request = generation_request
            .rebase_after_compaction(request_baselines.relevant_state_fingerprint());
    }
    // Sealing a typed receipt revokes tool authority. Use the remaining
    // generation to hand off the result, not to advertise another tool call.
    if authored_receipt_sealed() && !generation_request.terminal_completion_only {
        generation_request = generation_request.require_terminal_completion();
    }
    (generation_request, repair_revision)
}

pub(super) fn decide_follow_up(
    state: &mut TurnLoopState,
    admission: LogicalGenerationAdmission,
    model_needs_follow_up: bool,
    has_pending_input: bool,
) -> bool {
    match admission {
        LogicalGenerationAdmission::Regular => model_needs_follow_up || has_pending_input,
        LogicalGenerationAdmission::Terminal => has_pending_input,
        LogicalGenerationAdmission::WorkerHandoff | LogicalGenerationAdmission::Exhausted => {
            // Leave queued input for the next turn. A turn error here would
            // replace the worker's handback for its parent.
            state.defer_pending_input = true;
            false
        }
    }
}

pub(super) struct SettledFollowUp {
    pub(super) needs_follow_up: bool,
    pub(super) used_carried_delivery: bool,
    pub(super) convergence_decision: Option<SamplingConvergenceDecision>,
    pub(super) authoritative_wait_terminal_surface: Option<SurfacedToolResult>,
}

/// Settle the continuation, then let an exhausted budget withdraw it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_follow_up(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_execution: &mut TurnExecutionControl,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    ready_delivery: Option<NativeDelivery>,
    needs_follow_up: bool,
    has_pending_input: bool,
    logical_generation_budget: &LogicalGenerationBudget,
    progress_kinds: &[TurnTimingProgressKind],
    progressed: bool,
) -> SettledFollowUp {
    let SettledContinuation {
        mut needs_follow_up,
        used_carried_delivery,
        convergence_decision,
        authoritative_wait_terminal_surface,
        mut next_generation_request,
    } = settle_continuation(
        turn_context,
        turn_execution,
        request_baselines,
        request_signals,
        settled_state,
        ready_delivery,
        needs_follow_up,
        has_pending_input,
    );
    if needs_follow_up
        && generation_budget_blocks_follow_up(
            *logical_generation_budget,
            next_generation_request.as_ref(),
        )
    {
        state.defer_pending_input = true;
        report_logical_generation_budget_exhausted(
            sess.as_ref(),
            turn_context.as_ref(),
            &mut state.generation_budget_error_reported,
        )
        .await;
        needs_follow_up = false;
        next_generation_request = None;
    }
    turn_context.turn_timing_state.record_generation_outcome(
        progress_kinds.to_vec(),
        request_signals.structured_action_fingerprint(),
        request_signals.has_no_structured_actions(),
        !progressed,
    );
    state.pending_generation_request = next_generation_request;
    if request_signals.is_wait_only() {
        turn_context.turn_timing_state.record_wait_only_generation();
    }
    SettledFollowUp {
        needs_follow_up,
        used_carried_delivery,
        convergence_decision,
        authoritative_wait_terminal_surface,
    }
}
