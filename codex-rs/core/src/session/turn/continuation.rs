//! Decide how to continue one settled request. Execution control owns the evidence;
//! only the turn loop can admit another generation or publish a candidate.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::TurnTimingGenerationPurpose;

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

pub(super) fn rebase_generation_request_after_compaction(
    mut request: GenerationRequestDisposition,
    relevant_state_fingerprint: String,
) -> GenerationRequestDisposition {
    request.purpose = Some(if request.terminal_completion_only {
        TurnTimingGenerationPurpose::TerminalCompletionReasoning
    } else {
        TurnTimingGenerationPurpose::CompactionRecovery
    });
    request.relevant_state_fingerprint = relevant_state_fingerprint;
    request
}

pub(super) fn generation_needs_follow_up(
    generation_request: &GenerationRequestDisposition,
    model_needs_follow_up: bool,
    has_pending_input: bool,
) -> bool {
    if generation_request.terminal_completion_only {
        has_pending_input
    } else {
        model_needs_follow_up || has_pending_input
    }
}

pub(super) struct SettledContinuation {
    pub(super) needs_follow_up: bool,
    pub(super) used_carried_delivery: bool,
    pub(super) convergence_decision: Option<SamplingConvergenceDecision>,
    pub(super) authoritative_wait_terminal_surface: Option<SurfacedToolResult>,
    pub(super) next_generation_request: Option<GenerationRequestDisposition>,
}

pub(super) fn settle_continuation(
    turn_context: &TurnContext,
    turn_execution: &mut TurnExecutionControl,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    carried_delivery: Option<SamplingConvergenceDecision>,
    mut needs_follow_up: bool,
    has_pending_input: bool,
) -> SettledContinuation {
    let request_analysis = request_signals.analyze_settled_request();
    let used_carried_delivery = carried_delivery.is_some();
    let mut convergence_decision =
        if used_carried_delivery {
            carried_delivery
        } else if needs_follow_up && !has_pending_input {
            Some(turn_execution.evaluate_convergence_with_analysis(
                request_baselines,
                &request_analysis,
                settled_state,
            ))
        } else {
            None
        };
    let authoritative_wait_terminal_surface =
        convergence_decision.as_ref().and_then(|decision| {
            authoritative_wait_terminal_surface(
                decision,
                turn_context.final_output_json_schema.as_deref(),
                // Same ceiling chain as the exec cell budget: a message
                // that survived cell projection must not bounce to a
                // model re-emission turn here.
                turn_context
                    .config
                    .tool_output_token_limit
                    .unwrap_or(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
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
    let terminal_completion_required =
        convergence_decision.as_ref().is_some_and(|decision| {
            decision.continuation
                == ContinuationDisposition::TerminalCompletionRequired
        });
    if authoritative_wait_terminal_surface.is_some() {
        needs_follow_up = false;
    }
    let mut next_generation_request = needs_follow_up.then(|| {
        turn_execution.continuation_generation_request_with_analysis(
            request_baselines,
            &request_analysis,
            settled_state,
            has_pending_input,
        )
    });
    drop(request_analysis);
    if terminal_completion_required {
        next_generation_request = next_generation_request
            .map(GenerationRequestDisposition::require_terminal_completion);
    }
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
                adapter: result.adapter.clone(),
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
    // Guard notices carry their own cadence (re-armed assessment, one-shot
    // advice); exact-text deduplication would drop a due repeat assessment.
    // A proven-loop notice is already limited to one per relevant-state
    // epoch by the repeated-cycle owner; an authoritative wait starts a new
    // epoch, so its re-proven notice is delivered rather than deduplicated.
    if let Some(text) = directive
        && (guard.is_some() || proven_loop_activated || turn_execution.admit_directive(&text))
    {
        sess.record_conversation_items(
            turn_context,
            &[ResponseItem::Message {
                id: None,
                role: "developer".into(),
                content: vec![ContentItem::InputText { text }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
        )
        .await?;
        sess.note_steering(turn_context, "developer_message", match guard {
            Some(ConvergenceGuardKind::ProgressAssessment) => "progress_assessment",
            Some(ConvergenceGuardKind::BatchingAdvice) => "batching_advice",
            Some(ConvergenceGuardKind::WaitAdvice) => "wait_advice",
            None if proven_loop_activated => "loop_recovery",
            None => "owner_notice",
        }).await;
        turn_context
            .turn_timing_state
            .record_no_progress_directive();
        if let Some(guard) = guard {
            turn_execution.guard_notice_delivered(guard);
            turn_context
                .turn_timing_state
                .record_convergence_guard_notice(match guard {
                    ConvergenceGuardKind::ProgressAssessment => {
                        codex_turn_timing::ConvergenceGuardNotice::ProgressAssessment
                    }
                    ConvergenceGuardKind::BatchingAdvice => {
                        codex_turn_timing::ConvergenceGuardNotice::BatchingAdvice
                    }
                    ConvergenceGuardKind::WaitAdvice => {
                        codex_turn_timing::ConvergenceGuardNotice::WaitAdvice
                    }
                });
        }
    }
    Ok(())
}
