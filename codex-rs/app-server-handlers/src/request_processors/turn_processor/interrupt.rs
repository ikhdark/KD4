//! Owns stopping a turn.

use tracing::Instrument;

use super::TurnRequestProcessor;
use super::super::ConnectionRequestId;
use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::TurnInterruptParams;
use super::super::TurnInterruptResponse;
use super::super::TurnStatus;
use super::super::internal_error;
use super::super::invalid_request;
use super::super::outcome::PhaseOutcome;
use super::super::outcome::finish_phase;
use super::super::thread_access::load_thread;

const NO_TURN_TO_INTERRUPT: &str = "no active turn to interrupt";

fn validate_turn_interrupt_target(
    latest_turn: Option<(&str, &TurnStatus)>,
    is_running: bool,
    requested_turn_id: &str,
) -> Result<(), JSONRPCErrorError> {
    if let Some((latest_turn_id, status)) = latest_turn {
        if *status != TurnStatus::InProgress {
            return Err(invalid_request(NO_TURN_TO_INTERRUPT));
        }
        if latest_turn_id != requested_turn_id {
            return Err(invalid_request(format!(
                "expected active turn id {requested_turn_id} but found {latest_turn_id}"
            )));
        }
    } else if !is_running {
        return Err(invalid_request(NO_TURN_TO_INTERRUPT));
    }
    Ok(())
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_interrupt(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnInterruptParams,
        queue: &super::super::ThreadQueueRequestProcessor,
    ) -> Result<Option<TurnInterruptResponse>, JSONRPCErrorError> {
        let TurnInterruptParams { thread_id, turn_id } = params;
        let is_startup_interrupt = turn_id.is_empty();

        let (thread_uuid, thread) = load_thread(&self.thread_manager, &thread_id).await?;

        if is_startup_interrupt {
            let thread_state_manager = self.thread_state_manager.clone();
            let request_id = request_id.clone();
            let queue = queue.clone();
            // Own revocation and queue settlement together. Disconnect can
            // drop the ACK waiter, but must not interrupt an accepted Stop.
            return self
                .background_tasks
                .spawn(
                    async move {
                        let observation = codex_protocol::timing::observations::Span::start_queued(
                            "cancel_startup", &thread_id, "", &request_id.request_id.to_string(),
                            serde_json::json!({"connection_id":request_id.connection_id.0,
                                "boundary":"startup_installation_fence_not_unbounded_cleanup"}));
                        let active_turn = {
                            let state = thread_state_manager.thread_state(thread_uuid).await;
                            state.lock().await.in_progress_turn_id().map(str::to_owned)
                        };
                        let pending_turn = thread_state_manager.cancel_pending_turn_starts(thread_uuid).await;
                        let (_, claimed_compact) = thread.cancel_pending_manual_compacts(None);
                        // A stale app-server startup claim must not hide a
                        // different turn already installed in core.
                        let target = thread.interrupt_target_id().await.or_else(|| pending_turn.clone()).or(active_turn);
                        for revoked in pending_turn.as_deref().into_iter().chain(
                            target.as_deref().filter(|id| Some(*id) != pending_turn.as_deref()),
                        ) {
                            // Co-record revocation before reporting Stop. Recovery must not
                            // resurrect accepted initial input from either cancelled owner.
                            thread.cancel_start_input_receipts(revoked).await.map_err(|error| {
                                internal_error(format!("failed to persist startup cancellation: {error}"))
                            })?;
                        }
                        // Wait only for the installation fence, not for unbounded cleanup.
                        // Earlier preparations carry the revoked token even if not yet in core.
                        thread.wait_for_startup_cancellation().await.map_err(|error| {
                            internal_error(format!("failed to fence startup interrupt: {error}"))
                        })?;
                        // A compaction that claimed dispatch could have been
                        // replacing the earlier active turn at the first snapshot.
                        // Recheck only this previously identified successor.
                        let target = if let Some(claimed) = claimed_compact
                            && thread.interrupt_target_id().await.as_deref() == Some(claimed.as_str())
                        {
                            Some(claimed)
                        } else {
                            target
                        };
                        if let Some(target) = target {
                            let interrupted = thread.interrupt_turn_if_active(&target).await.map_err(|error| {
                                internal_error(format!("failed to interrupt startup turn: {error}"))
                            })?;
                            if !interrupted {
                                thread
                                    .interrupt_agents_left_running_by_failed_turn(Some(&target))
                                    .await;
                            }
                        } else {
                            // No turn to stop: Stop still reaches agents that a turn which
                            // ended on an error left running.
                            thread.interrupt_agents_left_running_by_failed_turn(None).await;
                        }
                        queue.pause_with_result(thread_uuid).await?;
                        finish_phase(Some(observation), PhaseOutcome::FencedAndQueuePaused);
                        Ok(Some(TurnInterruptResponse {}))
                    }
                    .in_current_span(),
                )
                .await
                .map_err(|error| internal_error(format!("startup interrupt task failed: {error}")))?;
        }

        let (cancelled_compact, claimed_compact) = thread.cancel_pending_manual_compacts(Some(&turn_id));
        if cancelled_compact {
            // Once revocation wins, its queue pause belongs to the runtime,
            // even if the connection drops before request bookkeeping or ACK.
            let pause = queue.pause_with_result(thread_uuid);
            self.outgoing.record_request_turn_id(request_id, &turn_id).await;
            pause.await?;
            return Ok(Some(TurnInterruptResponse {}));
        }
        if claimed_compact.is_some() {
            thread.wait_for_startup_cancellation().await.map_err(|error| {
                internal_error(format!("compaction dispatch is still pending: {error}"))
            })?;
        }

        // Record active-turn interrupts so we can reply when the terminal event arrives.
        let interrupt_reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_uuid).await;
            let core_turn_id = thread.interrupt_target_id().await;
            // An idle Stop may retry the exact failed turn, but must never target
            // a different remembered turn or bypass the active-turn ID check.
            if core_turn_id.is_none()
                && thread
                    .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
                    .await
            {
                return Ok(Some(TurnInterruptResponse {}));
            }
            let reservation = {
                let mut thread_state = thread_state.lock().await;
                validate_turn_interrupt_target(
                    core_turn_id.as_deref().map(|id| (id, &TurnStatus::InProgress)),
                    core_turn_id.is_some(),
                    &turn_id,
                )?;
                thread_state.reserve_interrupt(request_id.clone(), turn_id.clone())
            };

            self.outgoing
                .record_request_turn_id(request_id, &turn_id)
                .await;
            reservation
        };
        // Core checks identity while claiming terminal ownership. A completed
        // target must never turn this request into an interrupt of its successor.
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "cancel_turn", &thread_id, &turn_id, &request_id.request_id.to_string(),
            serde_json::json!({"connection_id":request_id.connection_id.0,
                "boundary":"core_interrupt_owner_not_client_ack"}));
        let interrupted = match thread.interrupt_turn_if_active(&turn_id).await {
            Ok(interrupted) => interrupted,
            Err(error) => {
                let state = self.thread_state_manager.thread_state(thread_uuid).await;
                let needs_response = state.lock().await.finish_interrupt(request_id);
                drop(interrupt_reservation);
                return if needs_response {
                    Err(internal_error(error.to_string()))
                } else {
                    Ok(None)
                };
            }
        };
        finish_phase(
            Some(observation),
            if interrupted { PhaseOutcome::InterruptClaimed } else { PhaseOutcome::TargetNoLongerActive },
        );
        if interrupted {
            // Let the listener acknowledge after terminal side effects (including
            // pausing queued prompts) have been persisted.
            interrupt_reservation.disarm();
            return Ok(None);
        }
        let state = self.thread_state_manager.thread_state(thread_uuid).await;
        let needs_response = state.lock().await.finish_interrupt(request_id);
        drop(interrupt_reservation);
        // Listener acknowledgment can win this race, as can a successor
        // turn. Neither discharges the already validated Stop for this ID.
        thread
            .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
            .await;
        Ok(needs_response.then_some(TurnInterruptResponse {}))
    }
}
