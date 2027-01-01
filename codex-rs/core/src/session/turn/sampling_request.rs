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
use super::generation_budget::LogicalGenerationAdmission;
use super::generation_budget::LogicalGenerationBudget;
use super::input::RecordedInputOutcome;
use super::loop_state::TurnLoopState;
use super::policy_audit::audit_effective_policy;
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
    step_context: &Arc<StepContext>,
    recorded_input: &RecordedInputOutcome,
    generation_id: ModelGenerationId,
    generation_request: &GenerationRequestDisposition,
    admission: LogicalGenerationAdmission,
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
    let (base_instructions, embedded_policy_source) = request_policy(turn_context);
    if generation_id.ordinal == 0 {
        if let Some(policy) = embedded_policy_source {
            // The compiled reference table is immutable across all
            // turns. Authored overrides may change between turns.
            static EMBEDDED_POLICY_AUDIT: std::sync::Once = std::sync::Once::new();
            EMBEDDED_POLICY_AUDIT.call_once(|| {
                audit_effective_policy(policy);
            });
        } else {
            audit_effective_policy(&base_instructions.text);
        }
    }
    // The partial/unavailable turn-diff warning tells the model not to claim
    // unchanged files; deliver it once, at this request boundary, not only to the UI.
    let diff_warning = turn_diff_tracker.lock().await.take_pending_model_warning();
    if let Some(message) = diff_warning {
        let item = request_context::developer_message(message);
        sess.record_conversation_items(turn_context.as_ref(), std::slice::from_ref(&item))
            .await?;
    }

    // Keep ordinary context in its original position. Persistent deadlines need the
    // clock at sampling, after any late effort update and tool-discovery wait.
    let defer_world_state = turn_context.persistent();
    if !defer_world_state && !step_context.needs_plugin_router() {
        *world_state = sess
            .record_step_world_state_if_changed(step_context.as_ref())
            .await?;
    }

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
        step_context.mcp_tool_snapshot().await,
        admission,
        *logical_generation_budget,
    )
    .await?;
    sess.record_reasoning_effort_override(turn_context).await?;
    sess.record_persistent_reminder(turn_context, &window_id).await?;
    if (defer_world_state || turn_context.persistent()) && !step_context.needs_plugin_router() {
        *world_state = sess
            .record_step_world_state_if_changed(step_context.as_ref())
            .await?;
    }
    // Keep this future lazy: the finalized router must record its source
    // notice before we snapshot and normalize history, so source changes
    // cannot discard a prematurely prepared snapshot.
    let sampling_request_input = Box::pin(async {
        // A yielded cell can finish an admitted launch between
        // requests. Register it before selecting ready receipts.
        if turn_execution.settle_late_commands() {
            turn_diff_tracker.lock().await.settle_edit_audit(true);
        }
        let process_ids = turn_execution.uncollected_command_ids();
        if !process_ids.is_empty() {
            let receipts = collect_ready_commands_before_history(
                sess,
                turn_context,
                process_ids,
            ).await?;
            if turn_execution.settle_pre_capture_commands(&receipts) {
                turn_diff_tracker.lock().await.settle_edit_audit(true);
            }
        }
        // Sweep only after ordered receipt custody and late collection.
        // This also covers a yielded cell without a subsequent tool relay.
        let (mut notices, failed_checks, changed_while_away) = tokio::join!(
            crate::tools::source_changes::reconcile(sess, step_context),
            crate::tools::check_history::take_notices(sess),
            crate::tools::handlers::workspace::changed_while_away::notice(sess, turn_context),
        );
        notices.extend(changed_while_away);
        notices.extend(failed_checks);
        if !notices.is_empty() {
            sess.record_conversation_items(turn_context, &notices).await?;
        }
        if !generation_request.terminal_completion_only {
            crate::agent::task_coordinator::report_waiting_workers(sess, turn_context).await?;
        }
        // Compare only launches admitted under this request's task and intent.
        if generation_id.ordinal != 0 && !generation_request.terminal_completion_only {
            crate::tools::reruns::report_changes(
                sess, turn_context, step_context.user_intent_epoch, cancellation_token,
            ).await?;
        }
        request_context::record_sampling_interventions(
            sess,
            turn_context,
            recorded_input.accepted_context_input,
            generation_request.terminal_completion_only,
            turn_execution,
        ).await?;
        if !generation_request.terminal_completion_only
            && let Some(route) = crate::session::candidate::first_run_route(turn_context, turn_diff_tracker).await
        {
            request_context::record_developer_steering(sess, turn_context, "run_route", route).await?;
            crate::session::topic_guides::note_offline_turn(turn_context);
        }
        if !generation_request.terminal_completion_only
            && let Some(turns) = crate::tools::handlers::project_history::earlier_edits::notice(
                sess, turn_context, turn_diff_tracker,
            ).await
        {
            request_context::record_developer_steering(sess, turn_context, "earlier_edits", turns).await?;
        }
        if !generation_request.terminal_completion_only {
            crate::session::topic_guides::record_due(sess, turn_context).await?;
        }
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
    .or_cancel(cancellation_token)
    .map(|result| result.unwrap_or(Err(CodexErr::TurnAborted)));

    let responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
        sess.installation_id.clone(),
        window_id,
        CodexResponsesRequestKind::Turn,
    );
    let soft_limit_waiver = state.soft_limit_waiver
        .take_for_request(step_context.user_intent_epoch, request_baselines);
    Box::pin(run_sampling_request(
        Arc::clone(sess),
        Arc::clone(step_context),
        Arc::clone(turn_diff_tracker),
        client_session,
        &responses_metadata,
        world_state,
        sampling_request_input,
        &mut state.first_router,
        &base_instructions,
        preparation_timing_guard,
        generation_request.clone(),
        soft_limit_waiver,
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
