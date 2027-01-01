//! Settle terminal history, usage and cleanup, including the fail-safe path.

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;

use crate::hook_runtime::run_turn_interrupt_hooks;
use crate::session::turn_context::TurnContext;
use crate::state::TurnTerminalPermit;
use codex_analytics::TurnProfileFact;
use codex_analytics::TurnTokenUsageFact;
use codex_otel::TURN_E2E_DURATION_METRIC;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::TurnAbortReason;

use codex_protocol::error::CodexErr;

use super::FORCED_INTERRUPTION_TIMEOUT;
use super::Session;
use super::TerminalFinalization;
use super::TurnTerminalOutcome;
use super::abort_worker_and_wait;
use super::failed_turn_agents::failed_turn_stops_agents;
use super::last_message_before_turn_error;
use super::terminal_timing::TurnEnding;
use super::terminal_timing::archive_terminal_timing;
use super::terminal_timing::terminal_event;
use super::unsaved_turn_record_warning;

/// Reading large worker folders took over a minute, and the user who pressed Stop waited for it.
const STOPPED_TURN_COVERAGE_LIMIT: Duration = Duration::from_secs(2);

impl Session {
    /// The turn whose work has ended, once its last records are written. An error names a turn that
    /// still writes them after `limit`.
    pub(crate) async fn wait_for_turn_finalization(&self, limit: Duration) -> Result<Option<String>, String> {
        let terminal = {
            let active = self.active_turn.lock().await;
            active.as_ref().filter(|turn| turn.task.is_none()).and_then(|turn| turn.terminal.clone())
        };
        let Some(terminal) = terminal else { return Ok(None) };
        let turn_id = terminal.turn_id().to_owned();
        match tokio::time::timeout(limit, terminal.wait_completed()).await {
            Ok(_) => Ok(Some(turn_id)),
            Err(_) => Err(turn_id),
        }
    }

    pub(super) async fn finalize_turn_terminal(self: &Arc<Self>, finalization: &mut TerminalFinalization) {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();

        // Stopping the worker can take half a minute, and a finished answer need not wait for it.
        if finalization.abort_reason == Some(TurnAbortReason::Interrupted) {
            crate::output_item_completion::publish_interrupted_final_output(self, &turn_context).await;
        }
        let (requires_abort_cleanup, known_fatal_error, stopped_agents) = self
            .stop_worker_with_owned_agents(finalization, &turn_context)
            .await;
        if finalization.abort_reason.is_some() {
            self.settle_paired_lifecycle(finalization).await;
        }
        self.services
            .command_execution
            .finish_turn_before_terminal(&turn_context.sub_id)
            .await;

        // Settle request counts before abort/lifecycle observers can close the
        // actor's metric scope. No persistence or extension callback is awaited.
        let usage_changed = self.settle_terminal_task_usage(&turn_context).await;
        let task_abort_reason = finalization
            .abort_reason
            .as_ref()
            .filter(|_| requires_abort_cleanup);
        if let Some(finalize) =
            finalization.task.task.finalize(self, &turn_context, task_abort_reason)
        {
            finalize.await;
        }
        if usage_changed {
            self.send_token_count_event(turn_context.as_ref()).await;
        }
        self.record_settled_task_usage(&turn_context).await;

        // Accepted tool completions can still own context extraction and identity
        // preparation after the sampling worker stops. Let their ordered commits
        // finish before synthesizing outputs for calls that truly have none.
        // Execution and its durable record are separate outcomes, so a record
        // that could not be saved is reported to the client, not only logged.
        let mut unsaved_records = self.save_outstanding_records(finalization, &turn_context).await;
        let has_answer = finalization.abort_reason.is_none()
            && matches!(&finalization.outcome, TurnTerminalOutcome::Completed { result }
                if result.accepted_final_message.is_some() || result.surfaced_result.is_some());
        let coverage_limit = (finalization.abort_reason == Some(TurnAbortReason::Interrupted))
            .then_some(STOPPED_TURN_COVERAGE_LIMIT);
        crate::session::candidate::save_unfinished_work(self, &turn_context, has_answer, coverage_limit).await;
        turn_context.turn_timing_state.begin_finalization();

        let abort_reason = finalization.abort_reason.clone();
        self.emit_worker_join_failure_before_terminal(finalization, turn_context.as_ref())
            .await;

        self.record_interruption_marker(&turn_context, &mut unsaved_records, &abort_reason, &stopped_agents).await;
        if !unsaved_records.is_empty() {
            self.send_terminal_record_warning(
                &turn_context.sub_id,
                unsaved_turn_record_warning(&turn_context.sub_id, &unsaved_records.join("; ")),
            )
            .await;
        }

        // Quiescing a broken worker is not permission to discard acknowledged
        // input. Recovery retains it; allows_pending_input_restart still forbids
        // automatic resampling after worker failure.
        finalization.restart_for_pending_input =
            if matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_)) {
                self.input_queue
                    .clear_pending_for_turn_state(finalization.turn_state.as_ref())
                    .await;
                false
            } else {
                self.input_queue
                    .recover_pending_input_for_turn_state(finalization.turn_state.as_ref(), /*suppress_mail_start*/ false)
                    .await
            };

        // Interrupt hooks have always observed shutdown aborts; keep that.
        if matches!(
            abort_reason,
            Some(TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)
        ) {
            run_turn_interrupt_hooks(self, &turn_context).await;
        }

        let turn_tool_calls = finalization.turn_state.lock().await.tool_calls;

        let repaired_tool_timings = turn_context
            .turn_timing_state
            .repair_terminal_tool_timing_after_durable_projection();
        if repaired_tool_timings > 0 {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                repaired_tool_timings,
                "repaired terminal tool timing pairs from durable output projections"
            );
        }
        if tokio::time::timeout(
            Duration::from_secs(1),
            turn_context
                .turn_timing_state
                .wait_for_tool_closure_after_seal(),
        )
        .await
        .is_err()
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "tool closure did not complete before terminal publication"
            );
        }

        let (last_agent_message, surfaced_result, required_tool_terminal) =
            match &finalization.outcome {
                TurnTerminalOutcome::Completed { result } => (
                    result.last_agent_message.clone(),
                    result.surfaced_result.clone(),
                    result.required_tool_terminal.clone(),
                ),
                _ => (None, None, None),
            };
        let error = match &finalization.outcome {
            TurnTerminalOutcome::ReturnedError(CodexErr::TurnAborted) => None,
            TurnTerminalOutcome::ReturnedError(err) => Some(err.to_error_event(None)),
            TurnTerminalOutcome::WorkerJoinFailed(_) => Some(ErrorEvent {
                message: "The turn worker failed before completing normally.".to_string(),
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            }),
            _ => turn_context.terminal_error.lock().await.clone(),
        };
        // Required-operation stops are recoverable boundaries for the root, but
        // not successful worker handoffs. Preserve the typed tool diagnostic and
        // prevent auto-receipts from converting this stop into Completed.
        let error = error.or_else(|| {
            required_tool_terminal.as_ref()
                .filter(|_| matches!(turn_context.session_source, codex_protocol::protocol::SessionSource::SubAgent(_)))
                .map(|terminal| ErrorEvent {
                    message: terminal.message.clone(),
                    replay_disposition: None,
                    codex_error_info: Some(CodexErrorInfo::Other),
                })
        });
        if let Some(error) = error.as_ref()
            && !known_fatal_error
            && (abort_reason.is_none()
                || matches!(
                    finalization.outcome,
                    TurnTerminalOutcome::WorkerJoinFailed(_)
                ))
        {
            // Preserve the fallback for terminal errors recorded during cleanup.
            if failed_turn_stops_agents(error, &finalization.outcome) {
                self.interrupt_spawned_agents_after_failed_turn(&turn_context)
                    .await;
            } else {
                self.leave_spawned_agents_running_after_failed_turn(&turn_context)
                    .await;
            }
        }
        let last_agent_message = if last_agent_message.is_none()
            && surfaced_result.is_none()
            && turn_context.final_output_json_schema.is_none()
        {
            required_tool_terminal
                .as_ref()
                .map(|terminal| terminal.message.clone())
        } else {
            last_agent_message
        };
        // A turn that ends on an error has no final answer. Report the last
        // message it showed instead of nothing, so clients and a parent agent
        // keep the visible result, and say how the turn ended.
        let last_agent_message = match &error {
            Some(error)
                if last_agent_message.is_none()
                    && surfaced_result.is_none()
                    && abort_reason.is_none()
                    && turn_context.final_output_json_schema.is_none() =>
            {
                let history = self.clone_history().await;
                last_message_before_turn_error(
                    history.raw_items(),
                    &turn_context.sub_id,
                    &error.message,
                )
            }
            _ => last_agent_message,
        };
        // Freeze only after execution-affecting cleanup and result preparation.
        let timing_snapshot = turn_context
            .turn_timing_state
            .complete_snapshot(&self.thread_id.to_string(), &turn_context.sub_id);
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            thread_id = %self.thread_id, turn_id = %turn_context.sub_id,
            phase = "core_terminal_ready", clock = "unix_wall_ms",
            at_unix_ms = chrono::Utc::now().timestamp_millis(),
            "task boundary observation");
        if let Some(duration) = timing_snapshot.inclusive_duration() {
            turn_context.session_telemetry.record_duration(
                TURN_E2E_DURATION_METRIC,
                duration,
                &[("boundary", "core_terminal_snapshot")],
            );
        }
        let mut timing = archive_terminal_timing(&turn_context, self.thread_id, &timing_snapshot, |timing| {
            turn_context.attach_provider_interruption(timing);
            if let TurnTerminalOutcome::Completed { result } = &finalization.outcome {
                timing.stop_cause = result.stop_cause;
                timing.completion_assessment = result.completion_assessment.clone();
                timing.final_answer = Some(codex_protocol::protocol::TurnFinalAnswer {
                    tail: if error.is_none() && abort_reason.is_none() {
                        turn_context.turn_timing_state.final_tail(
                            result.accepted_final_message.as_ref(),
                            result.surfaced_result.as_ref(),
                        )
                    } else {
                        None
                    },
                    message: if error.is_none() && abort_reason.is_none() {
                        result.accepted_final_message.clone()
                    } else {
                        None
                    },
                });
                let message = timing.final_answer.as_ref().and_then(|answer| answer.message.as_ref());
                timing.measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion":1}))["finalRequest"] =
                    turn_context.turn_timing_state.accepted_final_request(message);
            }
        })
        .await;
        if let Some(disposition) = turn_context.extension_data.get::<codex_protocol::protocol::TurnTaskDisposition>() {
            timing.completion_assessment.get_or_insert_with(Default::default)
                .task_disposition = Some((*disposition).clone());
        }
        if !unsaved_records.is_empty() {
            timing
                .completion_assessment
                .get_or_insert_with(Default::default)
                .verification_gaps
                .push(unsaved_turn_record_warning(
                    &turn_context.sub_id,
                    &unsaved_records.join("; "),
                ));
        }
        if let Some(refusals) = turn_context
            .extension_data
            .get::<crate::agent::task_capabilities::CapabilityRefusals>()
        {
            refusals.apply_to(
                timing.completion_assessment.get_or_insert_with(Default::default),
                turn_context.agent_task_binding.get().is_some_and(Option::is_some),
            );
        }
        let timing = Arc::new(timing);
        if finalization
            .permit
            .as_ref()
            .is_some_and(TurnTerminalPermit::try_claim_analytics_emission)
        {
            self.services
                .analytics_events_client
                .track_turn_profile(TurnProfileFact {
                    turn_id: turn_context.sub_id.clone(),
                    profile: timing_snapshot.sampling_profile.clone(),
                    timing: Some(Arc::clone(&timing)),
                });
        }
        let ending = match abort_reason.clone() {
            Some(reason) => TurnEnding::Aborted(reason),
            None => TurnEnding::Complete { last_agent_message, surfaced_result, error },
        };
        let event = terminal_event(&turn_context, &timing_snapshot, timing, ending);

        // Freeze accounting while this turn still owns the active slot. Deferred
        // reporting must never attribute a newer turn's tokens to this one.
        let turn_token_usage = turn_context.current_turn_usage();
        // The analytics turn event is emitted when `turn/completed` is observed and
        // rejects later facts, so usage must be queued before terminal publication.
        self.services
            .analytics_events_client
            .track_turn_token_usage(TurnTokenUsageFact {
                turn_id: turn_context.sub_id.clone(),
                thread_id: self.thread_id.to_string(),
                token_usage: turn_token_usage.clone(),
            });
        let restart_for_terminal_outcome = abort_reason == Some(TurnAbortReason::Interrupted)
            || finalization.outcome.left_input_for_next_turn();
        self.publish_terminal_outcome(
            finalization,
            event,
            restart_for_terminal_outcome,
            /*flush_after_publication*/ false,
        )
        .await;
        self.emit_post_terminal_metrics(turn_tool_calls, &turn_token_usage)
            .await;
    }

    async fn settle_terminal_task_usage(&self, turn_context: &TurnContext) -> bool {
        let timings = turn_context.request_timings();
        // A request beside the turn may have settled after the last publication.
        let mut unpublished = timings.len() > 1;
        for timing in timings {
            unpublished |= self.settle_request_usage(turn_context, &timing).await;
        }
        unpublished
    }

    async fn record_settled_task_usage(&self, turn_context: &TurnContext) {
        for timing in turn_context.request_timings() {
            self.persist_unpublished_sampling_receipts(&timing).await;
            self.record_unreported_model_usage(turn_context, &timing).await;
        }
        self.record_requests_beside_turn(turn_context).await;
    }

    async fn settle_paired_lifecycle(&self, finalization: &mut TerminalFinalization) {
        let turn_context = &finalization.task.turn_context;
        let gap = turn_context
            .paired_lifecycle()
            .settle(
                self,
                &turn_context.sub_id,
                FORCED_INTERRUPTION_TIMEOUT,
                finalization.selected_terminal_event.is_some(),
            )
            .await;
        if let Some(gap) = gap
            && finalization.paired_lifecycle_gap.as_ref() != Some(&gap)
        {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "{gap}");
            finalization.paired_lifecycle_gap = Some(gap);
        }
    }

    pub(super) async fn finalize_turn_terminal_fail_safe(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
    ) {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        turn_context.paired_lifecycle().seal();
        finalization.task.cancellation_token.cancel();
        abort_worker_and_wait(&finalization.task).await;
        self.settle_paired_lifecycle(finalization).await;
        self.settle_terminal_task_usage(&turn_context).await;
        self.record_settled_task_usage(&turn_context).await;
        self.services
            .command_execution
            .finish_turn_before_terminal(&turn_context.sub_id)
            .await;
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();
        if !matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_)) {
            finalization.restart_for_pending_input |= self
                .input_queue
                .recover_pending_input_for_turn_state(finalization.turn_state.as_ref(), /*suppress_mail_start*/ false)
                .await;
        } else if let Err(err) = self.revoke_pending_turn_input(&turn_context.sub_id, &finalization.turn_state).await {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "failed to revoke cancelled input receipts in fail-safe: {err}");
        }
        turn_context.turn_timing_state.resume_finalization();
        let timing_snapshot = turn_context
            .turn_timing_state
            .complete_snapshot(&self.thread_id.to_string(), &turn_context.sub_id);
        let timing = archive_terminal_timing(&turn_context, self.thread_id, &timing_snapshot, |timing| {
            turn_context.attach_provider_interruption(timing);
        })
        .await;
        let timing = Arc::new(timing);
        let ending = match finalization.abort_reason.clone() {
            Some(reason) => TurnEnding::Aborted(reason),
            None => {
                let message =
                    "The turn finalizer failed before ordinary terminal cleanup completed.".to_string();
                TurnEnding::Complete {
                    last_agent_message: Some(message.clone()),
                    surfaced_result: None,
                    error: Some(ErrorEvent {
                        message,
                        replay_disposition: None,
                        codex_error_info: Some(CodexErrorInfo::InternalServerError),
                    }),
                }
            }
        };
        let event = terminal_event(&turn_context, &timing_snapshot, timing, ending);
        self.input_queue
            .clear_pending_for_turn_state(finalization.turn_state.as_ref())
            .await;
        let restart_for_terminal_outcome =
            finalization.abort_reason == Some(TurnAbortReason::Interrupted)
                || finalization.outcome.left_input_for_next_turn();
        self.publish_terminal_outcome(
            finalization,
            event,
            restart_for_terminal_outcome,
            /*flush_after_publication*/ true,
        )
        .await;
    }
}
