//! Owns folding one completed request's outcomes into the turn's evidence.

use std::future::Future;
use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::AcceptedFinalMessage;
use codex_protocol::protocol::TurnTimingProgressKind;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;

use crate::session::context_window::ContextWindowTokenStatus;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::TurnExecutionControl;
use crate::output_item_completion::FinalizedAssistantOutput;
use crate::tools::context::SharedTurnDiffTracker;

use super::LOG_TARGET;
use super::background_completions::BackgroundCommandCompletion;
use super::loop_state::TurnLoopState;
use super::request_policy::no_prose_authorized;

async fn collect_post_sampling_state<A, B>(
    pending_input: impl Future<Output = A> + Send,
    token_status: impl Future<Output = B> + Send,
) -> (A, B) {
    tokio::join!(pending_input, token_status)
}

/// The progress this request made: its kinds, and whether there was any.
pub(super) async fn settle_request_evidence(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    background_completions: &[BackgroundCommandCompletion],
) -> (Vec<TurnTimingProgressKind>, bool) {
    // A worker's completed receipt closes its coverage row here,
    // before this boundary reads the plan debt.
    sess.settle_completed_delegations().await;
    turn_execution.refresh_plan(sess.services.plan_store.execution_snapshot().await);
    let fresh_failure = turn_execution.settle(request_signals, background_completions);
    turn_context.interventions.generation_completed();
    let rework_only = if fresh_failure || request_baselines.has_patch_effect(settled_state) {
        turn_diff_tracker.lock().await.settle_edit_audit(fresh_failure)
    } else {
        false
    };
    let (progress_kinds, progressed) = turn_execution.observe_progress(
        request_baselines,
        request_signals,
        settled_state,
        rework_only,
    );
    if let Some((guard, changed)) = turn_execution.take_guard_notice_outcome() {
        turn_context
            .turn_timing_state
            .record_steering_outcome(guard.steering_kind(), changed);
    }
    (progress_kinds, progressed)
}

pub(super) struct SampledOutput {
    pub(super) sampled_assistant_output: bool,
    pub(super) has_pending_input: bool,
    pub(super) token_status: Option<ContextWindowTokenStatus>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn observe_sampled_output(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_execution: &TurnExecutionControl,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    assistant_output: Option<FinalizedAssistantOutput>,
    final_message_candidate: Option<AcceptedFinalMessage>,
    tool_result_continuation: bool,
    model_needs_follow_up: bool,
    generation_request: &GenerationRequestDisposition,
    cancellation_token: &CancellationToken,
) -> CodexResult<SampledOutput> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let output_revision = turn_execution
        .baselines_with_tool_exposure_revision(
            settled_state.mutation_revision,
            settled_state.tool_exposure_revision,
        )
        .relevant_state_fingerprint();
    let sampled_assistant_output = assistant_output.is_some();
    state.output_state.observe(
        assistant_output,
        final_message_candidate,
        output_revision,
        !tool_result_continuation,
        no_prose_authorized(turn_context),
    );
    if let Some(evidence) = request_signals.completion_evidence_key() {
        state.completion_evidence = Some(evidence);
    }
    // Overlap the usual continuation estimate with the input
    // check. Finals need no history snapshot unless a pending
    // input reopens work or tracing requests the measurement.
    let context_status = || super::super::context_window::context_window_token_status(
        sess.as_ref(),
        turn_context.as_ref(),
    );
    let (has_pending_input, token_status) = collect_post_sampling_state(
        sess.input_queue.has_pending_input(&sess.active_turn),
        async {
            if model_needs_follow_up && !generation_request.terminal_completion_only {
                Some(context_status().await)
            } else {
                None
            }
        },
    )
    .instrument(trace_span!(target: LOG_TARGET, "run_turn.collect_post_sampling_state"))
    .await;
    Ok(SampledOutput {
        sampled_assistant_output,
        has_pending_input,
        token_status,
    })
}
