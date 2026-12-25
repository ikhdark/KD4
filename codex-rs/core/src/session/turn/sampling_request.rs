//! Owns assembling one logical model request from the turn's history.

use std::sync::Arc;

use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use futures::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;

use crate::context_manager::ContextManager;
use crate::context_manager::PreparedPromptInput;
use crate::session::turn_context::TurnContext;
use crate::client::ModelClientSession;
use crate::context::world_state::WorldState;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tool_history::ModelGenerationId;
use crate::tools::context::SharedTurnDiffTracker;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingGuard;

use super::LOG_TARGET;
use super::background_completions::collect_ready_commands_before_history;
use super::generation_budget::ForcedTerminalReason;
use super::generation_budget::LogicalGenerationBudget;
use super::input::RecordedInputOutcome;
use super::loop_state::TurnLoopState;
use super::request_context;
use super::request_context::record_sampling_notices;
use super::request_policy::request_policy;
use super::sampling_attempt::SamplingRequestResult;
use super::sampling_retry::run_sampling_request;

pub(crate) fn prepare_sampling_prompt_for_client(
    history: ContextManager,
    turn_context: &TurnContext,
) -> PreparedPromptInput {
    history.prepare_for_sampling_prompt(&turn_context.model_info.input_modalities)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_logical_request(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_extension_data: &Arc<codex_extension_api::ExtensionData>,
    step_context: &Arc<StepContext>,
    recorded_input: &RecordedInputOutcome,
    generation_id: ModelGenerationId,
    generation_request: &GenerationRequestDisposition,
    budget_forced_terminal: Option<ForcedTerminalReason>,
    logical_generation_budget: &LogicalGenerationBudget,
    window_id: String,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    client_session: &mut ModelClientSession,
    world_state: &mut Arc<WorldState>,
    preparation_timing_guard: &mut Option<TurnTimingGuard>,
    cancellation_token: &CancellationToken,
) -> CodexResult<(SamplingRequestResult, Arc<[ResponseItem]>)> {
    // Resolve once so checkpoint references and this request use
    // the same effective policy, including any explicit override.
    let (base_instructions, embedded_policy_source) = request_policy(&turn_context).await;
    let checkpoint_policy = match embedded_policy_source {
        Some(source) => source,
        None => &base_instructions.text,
    };
    if generation_id.ordinal == 0 {
        if let Some(policy) = embedded_policy_source {
            // The compiled reference table is immutable across all
            // turns. Authored overrides may change between turns.
            static EMBEDDED_POLICY_AUDIT: std::sync::Once = std::sync::Once::new();
            EMBEDDED_POLICY_AUDIT.call_once(|| {
                super::super::workflow_checkpoint::audit_effective_policy_preflight(policy);
            });
        } else {
            super::super::workflow_checkpoint::audit_effective_policy_preflight(
                checkpoint_policy,
            );
        }
    }
    // The partial/unavailable turn-diff warning tells the model not to claim
    // unchanged files; deliver it once, at this request boundary, not only to the UI.
    let (diff_warning, checkpoint_activity) = {
        let mut tracker = turn_diff_tracker.lock().await;
        (tracker.take_pending_model_warning(), tracker.workflow_checkpoint_activity())
    };
    if let Some(message) = diff_warning {
        let item = request_context::developer_message(message);
        sess.record_conversation_items(turn_context.as_ref(), std::slice::from_ref(&item))
            .await?;
    }
    if let Some(id) = super::super::workflow_checkpoint::maybe_record_workflow_checkpoint(
        sess.as_ref(),
        turn_context.as_ref(),
        checkpoint_policy,
        checkpoint_activity,
        embedded_policy_source.is_some(),
    )
    .await?
    {
        // Exact retirement can retry the same unsampled history without
        // appending another reminder. Keep the original ID until sampled.
        state.unsampled_checkpoint = Some(id);
    }

    *world_state = sess
        .record_step_world_state_if_changed(step_context.as_ref())
        .await?;

    // Request preparation includes notices, routing, and the history snapshot. Pending-turn
    // planning, hooks, input recording, and analytics above remain owned
    // orchestration, but are not part of the model-request preparation lane.
    // The guard is consumed at dispatch, so begin it again for every
    // logical generation rather than measuring only the first request.
    turn_context
        .turn_timing_state
        .begin_request_preparation(preparation_timing_guard);

    record_sampling_notices(
        sess.as_ref(),
        turn_context.as_ref(),
        step_context.plan_sampling_revision.as_ref(),
        step_context.mcp_tool_snapshot().await,
        budget_forced_terminal,
        *logical_generation_budget,
    )
    .await?;
    sess.record_reasoning_effort_override(&turn_context).await?;
    // Keep this future lazy: the finalized router must record its source
    // notice before we snapshot and normalize history, so source changes
    // cannot discard a prematurely prepared snapshot.
    let sampling_request_input = Box::pin(async {
        // A yielded cell can finish an admitted launch between
        // requests. Register it before selecting ready receipts.
        if turn_execution.settle_late_commands() {
            turn_context.interventions.late_failure();
            turn_diff_tracker.lock().await.settle_edit_audit(true);
        }
        let process_ids = turn_execution.pending_command_process_ids();
        if !process_ids.is_empty() {
            let receipts = collect_ready_commands_before_history(
                &sess,
                &turn_context,
                process_ids,
            ).await?;
            if turn_execution.settle_pre_capture_commands(&receipts) {
                turn_context.interventions.late_failure();
                turn_diff_tracker.lock().await.settle_edit_audit(true);
            }
        }
        // Sweep only after ordered receipt custody and late collection.
        // This also covers a yielded cell without a subsequent tool relay.
        let notices = crate::tools::source_changes::reconcile(&sess, &step_context).await;
        if !notices.is_empty() {
            sess.record_conversation_items(&turn_context, &notices).await?;
        }
        // A new user message is answered before anything is repeated.
        if generation_id.ordinal != 0 && !generation_request.terminal_completion_only {
            crate::tools::reruns::repeat_changed(
                &sess, &turn_context, &cancellation_token,
            ).await?;
        }
        request_context::record_sampling_interventions(
            &sess,
            &turn_context,
            recorded_input.accepted_context_input,
            generation_request.terminal_completion_only,
            &turn_execution,
        ).await?;
        let history_snapshot_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::HistorySnapshot);
        let history = sess.clone_history().await;
        drop(history_snapshot_guard);
        let normalization_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::Normalization);
        let prepared = prepare_sampling_prompt_for_client(history, turn_context.as_ref());
        drop(normalization_guard);
        Ok::<_, CodexErr>(prepared)
    })
    .instrument(trace_span!(target: LOG_TARGET, "run_turn.prepare_sampling_request_input"))
    // A blocked history snapshot must not delay interruption until
    // the task owner's forced-abort timeout.
    .or_cancel(&cancellation_token)
    .map(|result| result.unwrap_or(Err(CodexErr::TurnAborted)));

    let responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
        sess.installation_id.clone(),
        window_id,
        CodexResponsesRequestKind::Turn,
    );
    let pending_waiver = std::mem::take(&mut state.pending_soft_limit_waiver);
    state.soft_compaction_deferred |= pending_waiver;
    Box::pin(run_sampling_request(
        Arc::clone(&sess),
        Arc::clone(&step_context),
        Arc::clone(&turn_extension_data),
        Arc::clone(&turn_diff_tracker),
        client_session,
        &responses_metadata,
        world_state,
        sampling_request_input,
        &mut state.first_router,
        &base_instructions,
        preparation_timing_guard,
        generation_request.clone(),
        pending_waiver || state.one_request_soft_limit_waiver.as_ref().is_some_and(|(epoch, fingerprint)|
            *epoch == step_context.user_intent_epoch
                && *fingerprint == request_baselines.relevant_state_fingerprint()),
        generation_id.clone(),
        request_signals.clone(),
        &mut state.pending_continuation_cause,
        &mut state.stream_interruption_recovery,
        cancellation_token.child_token(),
    ))
    .instrument(trace_span!(target: LOG_TARGET, "run_sampling_request",
        turn_id = %step_context.turn.sub_id,
        model = %step_context.turn.model_info.slug,
        cwd = %step_context.turn.cwd().display()))
    .await
}
