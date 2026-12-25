//! Owns following one submitted turn until it is settled.

use std::collections::VecDeque;

use codex_app_server::in_process::InProcessClientHandle;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::TurnInterruptParams;
use codex_app_server_protocol_types::TurnInterruptResponse;
use codex_app_server_protocol_types::TurnStatus;
use tracing::info;
use tracing::warn;

use super::ExecSession;
use super::interrupts::PendingInterrupt;
use crate::CodexStatus;
use crate::recovery;
use crate::recovery::recover_completed_turn_items;
use crate::recovery::should_backfill_turn_completed_items;
use crate::server::handle_server_request;
use crate::server::lagged_event_warning_message;
use crate::server::prepare_server_notification;
use crate::server::should_process_notification;

impl ExecSession {
    pub(super) async fn follow_turn(
        &mut self,
        client: &mut InProcessClientHandle,
        bootstrap_events: &mut VecDeque<InProcessServerEvent>,
        exec_span: &tracing::Span,
        task_id: String,
    ) {
        let Self { output, interrupts, request_ids, thread_id, json_mode, outcome } = self;
        let mut recovery_state = recovery::ExecRecoveryState::default();
        info!(target: crate::EXEC_LOG_TARGET, "Sent prompt with event ID: {task_id}");
        exec_span.record("turn.id", task_id.as_str());
        let mut streamed_final_message_seen = false;
        let interrupt_handle = client.sender();
        let interrupt_id = request_ids.next();
        let request_interrupt = || {
            let handle = interrupt_handle.clone();
            let request = ClientRequest::TurnInterrupt {
                request_id: interrupt_id.clone(),
                params: TurnInterruptParams {
                    thread_id: thread_id.clone(),
                    turn_id: task_id.clone(),
                },
            };
            Some(Box::pin(async move {
                handle
                    .request_typed::<TurnInterruptResponse>(request)
                    .await
                    .map_err(|error| error.to_string())
            }) as PendingInterrupt)
        };
        loop {
            let server_event = match interrupts.wait_for(
                async {
                    match bootstrap_events.pop_front() {
                        Some(event) => Some(event),
                        None => client.next_event().await,
                    }
                },
                &request_interrupt
            ).await {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(message) => {
                    outcome.stream_error = Some(message);
                    break;
                }
            };
            let render_result = match server_event {
                InProcessServerEvent::ServerRequest(request) => {
                    if let Err(message) = interrupts.wait_for(
                        handle_server_request(client, request, &mut outcome.error_seen),
                        &request_interrupt
                    ).await {
                        outcome.stream_error = Some(message);
                        break;
                    }
                    continue;
                }
                InProcessServerEvent::ServerNotification(mut notification) => {
                    if !should_process_notification(
                        &notification,
                        thread_id,
                        &task_id,
                    ) {
                        continue;
                    }
                    let received_at = u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok();
                    recovery_state.backfill_complete_stream(&mut notification);
                    if should_backfill_turn_completed_items(&notification) {
                        let read_handle = client.sender();
                        let preparation = prepare_server_notification(
                            thread_id,
                            &task_id,
                            streamed_final_message_seen,
                            &mut notification,
                            async |completion| {
                                recover_completed_turn_items(&read_handle, request_ids, completion).await
                            },
                        );
                        match interrupts.wait_for(preparation, &request_interrupt).await.and_then(std::convert::identity) {
                            Ok(false) => continue,
                            Ok(true) => {}
                            Err(message) => {
                                outcome.stream_error = Some(message);
                                break;
                            }
                        }
                    }
                    recovery_state.observe(&notification);
                    let terminal = match &notification {
                        ServerNotification::Error(payload) if !payload.will_retry => {
                            outcome.error_seen = true;
                            None
                        }
                        ServerNotification::TurnCompleted(payload) =>
                            Some(payload.turn.status.clone()).filter(|status| *status != TurnStatus::InProgress),
                        _ => None,
                    };
                    outcome.error_seen |= matches!(&terminal, Some(TurnStatus::Failed | TurnStatus::Interrupted));
                    // Once terminal is known, the local deadline/second signal
                    // still bounds delivery, but no new turn/interrupt is needed.
                    let request_if_active = || {
                        if terminal.is_none() { request_interrupt() } else { None }
                    };
                    let rendered = interrupts.wait_for(
                        output.run(move |processor| {
                            processor.record_server_notification_received(received_at);
                            let status = processor.process_server_notification(notification);
                            (status, processor.has_streamed_final_message())
                        }),
                        request_if_active
                    ).await.and_then(std::convert::identity);
                    outcome.terminal_notification_seen |= terminal.is_some() && rendered.is_ok();
                    rendered
                }
                InProcessServerEvent::Lagged { skipped } => {
                    recovery_state.mark_gap();
                    let message = lagged_event_warning_message(skipped);
                    warn!(target: crate::EXEC_LOG_TARGET, "{message}");
                    interrupts.wait_for(
                        output.run(move |processor| {
                            let status = processor.process_warning(message);
                            (status, processor.has_streamed_final_message())
                        }),
                        &request_interrupt
                    ).await.and_then(std::convert::identity)
                }
            };
            match render_result {
                Ok(((status, has_final), error)) => {
                    streamed_final_message_seen = has_final;
                    let output_failed = error.is_some();
                    outcome.output_errors.extend(error);
                    outcome.unsubscribe = status == CodexStatus::InitiateShutdown;
                    if outcome.unsubscribe || (*json_mode && output_failed) {
                        break;
                    }
                }
                Err(message) => {
                    outcome.stream_error = Some(message);
                    break;
                }
            }
        }
    }
}
