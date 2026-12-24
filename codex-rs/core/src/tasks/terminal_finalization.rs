//! Settle terminal history, usage and cleanup, including the fail-safe path.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use tracing::trace;
use tracing::warn;

use crate::hook_runtime::run_turn_interrupt_hooks;
use crate::session::turn_context::TurnContext;
use crate::state::TurnTerminalPermit;
use codex_analytics::TurnProfileFact;
use codex_analytics::TurnTokenUsageFact;
use codex_code_mode::CancellationCause;
use codex_otel::TURN_E2E_DURATION_METRIC;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;

use codex_protocol::error::CodexErr;

use super::FORCED_INTERRUPTION_TIMEOUT;
use super::InterruptedTurnHistoryMarker;
use super::Session;
use super::TerminalFinalization;
use super::TurnTerminalOutcome;
use super::abort_worker_and_wait;
use super::failed_turn_agents::failed_turn_stops_agents;
use super::last_message_before_turn_error;
use super::quiesce_turn_tasks;
use super::turn_boundary_history_marker;
use super::unsaved_turn_record_warning;

impl Session {
    pub(super) async fn finalize_turn_terminal(self: &Arc<Self>, finalization: &mut TerminalFinalization) {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();

        let requires_abort_cleanup = matches!(
            finalization.outcome,
            TurnTerminalOutcome::Aborted(_) | TurnTerminalOutcome::WorkerJoinFailed(_)
        );
        if requires_abort_cleanup {
            trace!(target: "codex_core::tasks",
                task_kind = ?finalization.task.kind,
                sub_id = %turn_context.sub_id,
                "quiescing task before terminal finalization"
            );
            // Record the reason before signalling, so a tool woken by this
            // cancellation reports the turn's own abort rather than defaulting
            // to a user interrupt.
            if let Some(reason) = finalization.abort_reason.clone() {
                let _ = turn_context
                    .cancellation_cause
                    .set(CancellationCause::TurnAborted { reason });
            }
            finalization.task.cancellation_token.cancel();
        }

        let interrupted = finalization.abort_reason == Some(TurnAbortReason::Interrupted);
        let known_fatal_error = match &finalization.outcome {
            TurnTerminalOutcome::WorkerJoinFailed(_) => true,
            TurnTerminalOutcome::ReturnedError(error) if finalization.abort_reason.is_none() => {
                failed_turn_stops_agents(&error.to_error_event(None), &finalization.outcome)
            }
            TurnTerminalOutcome::Completed { .. } if finalization.abort_reason.is_none() => {
                turn_context.terminal_error.lock().await.as_ref().is_some_and(|error| {
                    failed_turn_stops_agents(error, &finalization.outcome)
                })
            }
            _ => false,
        };
        // Enqueue owned descendant stops alongside worker quiescence, before
        // history, command cleanup, and extension callbacks can stall it.
        tokio::join!(
            quiesce_turn_tasks(&mut finalization.task, requires_abort_cleanup),
            async {
                if interrupted {
                    // Reparented/detached and earlier-turn children are
                    // outside this turn's ownership fence.
                    self.interrupt_turn_owned_agents(&turn_context, false).await;
                } else if known_fatal_error {
                    self.interrupt_spawned_agents_after_failed_turn(&turn_context).await;
                }
            },
        );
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
        self.persist_unpublished_sampling_receipts(&turn_context).await;
        self.record_unreported_model_usage(turn_context.as_ref()).await;

        // Accepted tool completions can still own context extraction and identity
        // preparation after the sampling worker stops. Let their ordered commits
        // finish before synthesizing outputs for calls that truly have none.
        // Execution and its durable record are separate outcomes, so a record
        // that could not be saved is reported to the client, not only logged.
        let mut unsaved_records = Vec::new();
        if let Err(err) = self
            .flush_rollout_after_ordered_commits(&turn_context)
            .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to flush rollout before terminal event: {err}"
            );
            unsaved_records.push(format!("conversation history ({err})"));
        }
        if matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_))
            && let Err(err) = self.revoke_pending_turn_input(&turn_context.sub_id, &finalization.turn_state).await
        {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "failed to revoke cancelled input receipts: {err}");
            unsaved_records.push(format!("cancelled input receipts ({err})"));
        }
        if let Err(err) = self
            .persist_missing_call_outputs_durable(&turn_context)
            .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to persist missing tool outputs before terminal event: {err}"
            );
            unsaved_records.push(format!("synthesized tool outputs ({err})"));
        }
        if let Err(err) = self.flush_tool_history_persistence().await {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "failed to checkpoint tool history before terminal event: {err}");
            unsaved_records.push(format!("tool history ({err})"));
        }
        turn_context.turn_timing_state.begin_finalization();

        let abort_reason = finalization.abort_reason.clone();
        self.emit_worker_join_failure_before_terminal(finalization, turn_context.as_ref())
            .await;

        let history_marker = if matches!(
            abort_reason,
            Some(TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)
        ) {
            let mode = InterruptedTurnHistoryMarker::from_config(turn_context.config.as_ref());
            if matches!(mode, InterruptedTurnHistoryMarker::Disabled) {
                None
            } else if abort_reason == Some(TurnAbortReason::SessionShutdown) {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let guidance = crate::context::TurnAborted::shutdown_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                );
                turn_boundary_history_marker(mode, &guidance)
            } else {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let mut pending = history.tool_history_state_ref().pending_operation_calls();
                pending.extend(self.services.unified_exec_manager.pending_launch_calls().await);
                let guidance = crate::context::TurnAborted::interrupted_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                    matches!(mode, InterruptedTurnHistoryMarker::Developer),
                    &turn_context.sub_id, &pending,
                );
                turn_boundary_history_marker(mode, &guidance)
            }
        } else {
            None
        };
        if let Some(marker) = history_marker
            && let Err(err) = self
                .record_conversation_items_durable(&turn_context, std::slice::from_ref(&marker))
                .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to persist interrupted-turn marker before terminal event: {err}"
            );
            unsaved_records.push(format!("interrupted-turn marker ({err})"));
        }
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
        self.dispatch_terminal_lifecycle(finalization).await;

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

        let (last_agent_message, surfaced_result, required_tool_terminal, defer_pending_input) =
            match &finalization.outcome {
                TurnTerminalOutcome::Completed { result } => (
                    result.last_agent_message.clone(),
                    result.surfaced_result.clone(),
                    result.required_tool_terminal.clone(),
                    result.defer_pending_input,
                ),
                _ => (None, None, None, false),
            };
        let error = match &finalization.outcome {
            TurnTerminalOutcome::ReturnedError(CodexErr::TurnAborted) => None,
            TurnTerminalOutcome::ReturnedError(err) => Some(err.to_error_event(None)),
            TurnTerminalOutcome::WorkerJoinFailed(_) => Some(ErrorEvent {
                message: "The turn worker failed before completing normally.".to_string(),
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            }),
            _ => turn_context.terminal_error.lock().await.clone(),
        };
        // Required-operation stops are recoverable boundaries for the root, but
        // not successful worker handoffs. Preserve the typed tool diagnostic and
        // prevent legacy auto-receipts from converting this stop into Completed.
        let error = error.or_else(|| {
            required_tool_terminal.as_ref()
                .filter(|_| matches!(turn_context.session_source, codex_protocol::protocol::SessionSource::SubAgent(_)))
                .map(|terminal| ErrorEvent {
                    message: terminal.message.clone(),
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
                    // A stopping-gate failure deliberately withheld the draft. Do not
                    // reconstruct it as a previously displayed assistant message.
                    && !matches!(&finalization.outcome, TurnTerminalOutcome::Completed { result }
                        if result.completion_assessment.as_ref()
                            .and_then(|assessment| assessment.task_disposition.as_ref())
                            .is_some_and(|disposition| crate::task_disposition::TaskSettlement::UnresolvedObligations.matches_action(disposition)))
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
        let mut archived_timing = timing_snapshot.protocol_timing();
        turn_context.turn_timing_state.retain_overflow_details(&mut archived_timing).await;
        let mut timing = archived_timing;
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
        crate::turn_timing::attach_wall_clock_profile(&mut timing);
        let mut timing = crate::turn_timing::retain_turn_timing_details(
            timing,
            &turn_context.config.codex_home,
            &self.thread_id.to_string(),
        )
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
        if finalization
            .permit
            .as_ref()
            .is_some_and(TurnTerminalPermit::try_claim_analytics_emission)
        {
            self.services
                .analytics_events_client
                .track_turn_profile(TurnProfileFact {
                    turn_id: turn_context.sub_id.clone(),
                    profile: timing_snapshot.legacy_profile.clone(),
                    timing: Some(timing.clone()),
                });
        }
        let event = if let Some(reason) = abort_reason.clone() {
            EventMsg::TurnAborted(TurnAbortedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                reason,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                timing: Some(Box::new(timing)),
            })
        } else {
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn_context.sub_id.clone(),
                last_agent_message,
                surfaced_result,
                error,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                time_to_first_token_ms: timing_snapshot.time_to_first_token_ms,
                timing: Some(Box::new(timing)),
            })
        };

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
            || required_tool_terminal.is_some()
            || defer_pending_input;
        let cleared_active_turn = self
            .publish_terminal_outcome(
                finalization,
                event,
                restart_for_terminal_outcome,
                /*flush_and_observe_idle*/ false,
            )
            .await;
        self.emit_post_terminal_metrics(turn_tool_calls, &turn_token_usage)
            .await;

        if cleared_active_turn {
            self.emit_thread_idle_lifecycle_if_idle().await;
        }
    }

    async fn settle_terminal_task_usage(&self, turn_context: &TurnContext) -> bool {
        let recovered = self.settle_observed_model_usage(turn_context).await;
        let unaccounted = turn_context.turn_timing_state.unaccounted_model_request_count();
        if unaccounted != 0 {
            let replace_last = !turn_context.turn_timing_state.latest_dispatched_model_usage_observed();
            self.record_missing_model_usage(turn_context, unaccounted, replace_last).await;
        }
        unaccounted != 0 || recovered != 0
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
        self.persist_unpublished_sampling_receipts(&turn_context).await;
        self.record_unreported_model_usage(&turn_context).await;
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
        if AssertUnwindSafe(self.dispatch_terminal_lifecycle(finalization))
            .catch_unwind()
            .await
            .is_err()
        {
            warn!(target: "codex_core::tasks", turn_id = %turn_context.sub_id, "turn lifecycle observer panicked during fail-safe cleanup");
        }
        turn_context.turn_timing_state.resume_finalization();
        let timing_snapshot = turn_context
            .turn_timing_state
            .complete_snapshot(&self.thread_id.to_string(), &turn_context.sub_id);
        let mut archived_timing = timing_snapshot.protocol_timing();
        turn_context.turn_timing_state.retain_overflow_details(&mut archived_timing).await;
        let mut timing = archived_timing;
        crate::turn_timing::attach_wall_clock_profile(&mut timing);
        let timing = crate::turn_timing::retain_turn_timing_details(
            timing,
            &turn_context.config.codex_home,
            &self.thread_id.to_string(),
        )
        .await;
        let event = if let Some(reason) = finalization.abort_reason.clone() {
            EventMsg::TurnAborted(TurnAbortedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                reason,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                timing: Some(Box::new(timing)),
            })
        } else {
            let message =
                "The turn finalizer failed before ordinary terminal cleanup completed.".to_string();
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn_context.sub_id.clone(),
                last_agent_message: Some(message.clone()),
                surfaced_result: None,
                error: Some(ErrorEvent {
                    message,
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                time_to_first_token_ms: timing_snapshot.time_to_first_token_ms,
                timing: Some(Box::new(timing)),
            })
        };
        self.input_queue
            .clear_pending_for_turn_state(finalization.turn_state.as_ref())
            .await;
        let restart_for_terminal_outcome = match &finalization.outcome {
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted) => true,
            TurnTerminalOutcome::Completed { result } => {
                result.required_tool_terminal.is_some() || result.defer_pending_input
            }
            _ => false,
        };
        self.publish_terminal_outcome(
            finalization,
            event,
            restart_for_terminal_outcome,
            /*flush_and_observe_idle*/ true,
        )
        .await;
    }
}
