//! Detach the terminal turn, publish the selected event and dispatch lifecycle notifications.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use tracing::Span;

use crate::session::turn_context::TurnContext;
use codex_otel::TURN_TOKEN_USAGE_METRIC;
use codex_otel::TURN_TOOL_CALL_METRIC;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;

use super::Session;
use super::TerminalFinalization;
use super::TurnTerminalOutcome;
use super::WorkerJoinFailure;

impl Session {
    pub(super) async fn detach_terminal_turn(&self, finalization: &mut TerminalFinalization) -> bool {
        if finalization.coordinator.interaction_released() {
            return false;
        }
        self.services
            .code_mode_service
            .retire_delivery_turn(&finalization.task.turn_context.sub_id);
        let turn = &finalization.task.turn_context;
        crate::hook_runtime::lifecycle_hooks(turn).unwrap_or_else(|| self.hooks())
            .finish_turn(self.session_id().into(), &turn.sub_id);
        drop(finalization.task._agent_execution_guard.take());
        let mut active = self.active_turn.lock().await;
        if active.as_ref().is_some_and(|active_turn| {
            active_turn.task.is_none()
                && Arc::ptr_eq(&active_turn.turn_state, &finalization.turn_state)
        }) {
            *active = None;
        }
        let detached = active.as_ref().is_none_or(|active_turn| {
            !Arc::ptr_eq(&active_turn.turn_state, &finalization.turn_state)
        });
        self.terminal_interaction_pending
            .store(false, Ordering::Release);
        if let Some(permit) = finalization.permit.as_ref() {
            permit.mark_interaction_released();
        }
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            thread_id = %self.thread_id, turn_id = %finalization.task.turn_context.sub_id,
            phase = "interaction_released", clock = "unix_wall_ms",
            at_unix_ms = chrono::Utc::now().timestamp_millis(),
            "task boundary observation");
        detached
    }

    pub(super) async fn emit_post_terminal_metrics(
        &self,
        turn_tool_calls: u64,
        turn_token_usage: &TokenUsage,
    ) {
        self.services.session_telemetry.histogram(
            TURN_TOOL_CALL_METRIC,
            i64::try_from(turn_tool_calls).unwrap_or(i64::MAX),
            &[],
        );
        let current_span = Span::current();
        for (span_field, token_type, value) in [
            (
                "codex.turn.token_usage.input_tokens",
                "input",
                turn_token_usage.known_input(),
            ),
            (
                "codex.turn.token_usage.cached_input_tokens",
                "cached_input",
                turn_token_usage.known_cached_input(),
            ),
            (
                "codex.turn.token_usage.non_cached_input_tokens",
                "non_cached_input",
                turn_token_usage.known_non_cached_input(),
            ),
            (
                "codex.turn.token_usage.output_tokens",
                "output",
                turn_token_usage.known_output(),
            ),
            (
                "codex.turn.token_usage.reasoning_output_tokens",
                "reasoning_output",
                turn_token_usage.known_reasoning_output(),
            ),
            (
                "codex.turn.token_usage.total_tokens",
                "total",
                turn_token_usage.known_total(),
            ),
        ] {
            if let Some(value) = value {
                current_span.record(span_field, value);
                self.services.session_telemetry.histogram(
                    TURN_TOKEN_USAGE_METRIC,
                    value,
                    &[("token_type", token_type)],
                );
            }
        }
    }

    pub(super) async fn emit_worker_join_failure_before_terminal(
        &self,
        finalization: &mut TerminalFinalization,
        turn_context: &TurnContext,
    ) {
        if finalization.worker_failure_reported {
            return;
        }
        let TurnTerminalOutcome::WorkerJoinFailed(failure) = &finalization.outcome else {
            return;
        };
        let failure_kind = match failure {
            WorkerJoinFailure::Cancelled => "cancelled",
            WorkerJoinFailure::Panicked => "panicked",
        };
        let append_confirmed = self
            .send_terminal_worker_error(
                turn_context,
                ErrorEvent {
                    message: format!(
                        "The turn worker {failure_kind} before terminal bookkeeping completed."
                    ),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                },
            )
            .await;
        finalization.worker_error_append_unconfirmed = !append_confirmed;
        finalization.worker_failure_reported = true;
    }

    pub(super) async fn dispatch_terminal_lifecycle(&self, finalization: &mut TerminalFinalization) {
        if finalization.terminal_lifecycle_dispatched {
            return;
        }
        // A panic after an observer accepted its callback must not replay that callback.
        finalization.terminal_lifecycle_dispatched = true;
        let turn_context = &finalization.task.turn_context;
        if let Some(reason) = finalization.abort_reason.clone() {
            self.emit_turn_abort_lifecycle(reason, turn_context.extension_data.as_ref())
                .await;
        } else {
            self.emit_turn_stop_lifecycle(turn_context.extension_data.as_ref())
                .await;
        }
    }

    pub(super) async fn publish_terminal_outcome(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
        mut event: EventMsg,
        restart_for_terminal_outcome: bool,
        flush_and_observe_idle: bool,
    ) -> bool {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        let worker_error_gap = finalization.worker_error_append_unconfirmed.then_some(
            "Worker error notification was offered live, but its ordered append was not confirmed.",
        );
        for gap in finalization.paired_lifecycle_gap.as_deref().into_iter().chain(worker_error_gap) {
            let timing = match &mut event {
                EventMsg::TurnComplete(event) => &mut event.timing,
                EventMsg::TurnAborted(event) => &mut event.timing,
                _ => unreachable!("terminal publication only accepts terminal events"),
            };
            timing
                .get_or_insert_with(Default::default)
                .completion_assessment
                .get_or_insert_with(Default::default)
                .verification_gaps
                .push(gap.to_owned());
        }
        if finalization.terminal_dispatch_owner.is_none()
            && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
        {
            finalization.terminal_dispatch_owner = Some(self.services.agent_control.task_coordinator()
                .own_terminal_dispatch(binding.clone(), turn_context.sub_id.clone()));
        }
        // Only a retry can have an earlier append from this terminal owner.
        let recovering_publication = finalization.selected_terminal_event.is_some();
        // Preserve the original outcome even if publication panics before live acceptance.
        let event = finalization
            .selected_terminal_event
            .get_or_insert(event)
            .clone();
        let was_published = finalization.published_terminal_event.is_some();
        let published_event = self
            .publish_terminal_event(
                turn_context.as_ref(),
                event,
                &mut finalization.published_terminal_event,
                &mut finalization.terminal_dispatch_source,
                recovering_publication,
            )
            .await;
        if !was_published && finalization.published_terminal_event.is_some() {
            tracing::info!(target: "codex_task_observation", schema_version = 1,
                thread_id = %self.thread_id, turn_id = %turn_context.sub_id,
                phase = "terminal_published", clock = "unix_wall_ms",
                at_unix_ms = chrono::Utc::now().timestamp_millis(),
                "task boundary observation");
        }
        // Settle the live publication attempt and status transition before
        // successor admission. A refused send cannot hold admission forever.
        // Do not acquire task_start_gate here: a replacement holds it while
        // waiting for this coordinator. Optional post-dispatch work stays outside.
        let cleared_active_turn = self.detach_terminal_turn(finalization).await;
        let restart_allowed = cleared_active_turn
            && finalization
                .outcome
                .allows_pending_input_restart(finalization.published_terminal_event.as_ref());
        let restart_requested =
            restart_for_terminal_outcome || finalization.restart_for_pending_input;
        let wake = async {
            // Mail received before detach may already have tried the terminal
            // fence. Never wake for a refused terminal or a failed turn.
            if restart_allowed
                && (restart_requested || self.input_queue.has_trigger_turn_mailbox_items().await)
            {
                self.maybe_start_turn_for_pending_work().await;
            }
        };
        let after_publication = async {
            if !finalization.terminal_post_dispatch_completed {
                // Commit the result before polling cleanup or wake, which
                // can panic. Recovery must not replay a settled dispatch.
                // The durable reconciliation and mailbox delivery are keyed
                // to this event. Timeout leaves the same event with the retry
                // owner, rather than re-publishing it or sampling another turn.
                finalization.terminal_post_dispatch_completed = tokio::time::timeout(
                    Duration::from_secs(5),
                    self.finish_terminal_event_dispatch(&turn_context, &published_event),
                )
                .await
                .unwrap_or(false);
            }
            if flush_and_observe_idle {
                let _ = self.flush_rollout().await;
                if cleared_active_turn {
                    self.emit_thread_idle_lifecycle_if_idle().await;
                }
            }
        };
        let has_parent_dispatch = matches!(
                &turn_context.session_source,
                codex_protocol::protocol::SessionSource::SubAgent(
                    codex_protocol::protocol::SubAgentSource::ThreadSpawn { agent_path: Some(_), .. }
                )
            );
        if restart_allowed && !has_parent_dispatch {
            // Independent ready work can use the released interaction slot
            // without waiting for optional flush or idle bookkeeping.
            let ((), wake_result) = tokio::join!(after_publication, AssertUnwindSafe(wake).catch_unwind());
            if let Err(payload) = wake_result {
                std::panic::resume_unwind(payload);
            }
        } else if restart_allowed {
            // Give child handoff its healthy-path order ahead of local reuse
            // of the child slot, without turning a stalled handoff into a fence.
            tokio::pin!(after_publication);
            tokio::select! {
                biased;
                () = &mut after_publication => wake.await,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let ((), wake_result) = tokio::join!(
                        after_publication,
                        AssertUnwindSafe(wake).catch_unwind(),
                    );
                    if let Err(payload) = wake_result {
                        std::panic::resume_unwind(payload);
                    }
                }
            }
        } else {
            after_publication.await;
        }
        cleared_active_turn
    }
}
