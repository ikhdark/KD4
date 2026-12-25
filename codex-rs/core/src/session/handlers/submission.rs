use super::*;
use super::shutdown::PersistenceShutdownError;
use super::shutdown::RuntimeShutdown;
use super::shutdown::finish_shutdown;
use super::shutdown::shutdown_session_runtime;
use super::shutdown::shutdown_thread_persistence;
use async_channel::Receiver;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::protocol::Submission;
use tracing::info_span;
use tracing::debug;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use crate::session::session::Session;
use std::sync::Arc;
use tracing::Instrument;
use tracing::warn;

fn is_cancellable_preparation(op: &Op) -> bool {
    matches!(op, Op::UserInput { .. } | Op::Compact)
}

#[derive(Default)]
struct PreparationAborts {
    tail: Option<tokio::task::JoinHandle<()>>,
}

impl PreparationAborts {
    async fn cancel_queued(
        &mut self,
        sess: &Arc<Session>,
        queued: crate::session::QueuedSubmission,
        reason: TurnAbortReason,
    ) {
        let cancellable = is_cancellable_preparation(&queued.submission.op);
        let id = queued.submission.id.clone();
        self.cancel(sess, id, cancellable, reason, Some(queued)).await;
    }

    async fn cancel(
        &mut self,
        sess: &Arc<Session>,
        id: String,
        cancellable: bool,
        reason: TurnAbortReason,
        queued: Option<crate::session::QueuedSubmission>,
    ) {
        // Reject admission immediately, even behind a stalled earlier append.
        let event = cancel_preparation(sess, id, reason).await;
        if !cancellable {
            return;
        }
        // Keep the queue bounded and its aborts ordered, without making the
        // control loop wait for the rollout lock. Retirement joins these same
        // producers, including any accepted during the final buffer drain.
        let previous = self.tail.take();
        self.tail = Some(sess.terminal_tasks.spawn({
            let sess = Arc::clone(sess);
            async move {
                // Keep both the admission permit and any manual compact ID
                // reserved until publication, just as in inline dispatch.
                let _queued = queued;
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                sess.send_event_raw(event).await;
            }
            .in_current_span()
        }));
    }
}

pub(in crate::session) async fn submission_loop(
    sess: Arc<Session>,
    rx_sub: Receiver<crate::session::QueuedSubmission>,
) {
    let _execution_permit_thread_cleanup = sess
        .services
        .agent_control
        .execution_permit_thread_cleanup(sess.thread_id);
    // A single owned future preserves settings/start order. Control messages
    // can bypass slow preparation; dropping that future prevents cancelled
    // preparation from installing a task later. Ordinary admission permits bound
    // the deferred queue, so receiving controls never stops when it fills.
    let mut ordered = std::collections::VecDeque::new();
    let mut pending: Option<(String, bool, futures::future::BoxFuture<'static, bool>)> = None;
    let mut shutdown_received = false;
    let mut exec_approval_tail = None;
    let mut aborts = PreparationAborts::default();
    let mut shutdown_runtime: Option<(
        String,
        futures::future::BoxFuture<'static, RuntimeShutdown>,
    )> = None;
    loop {
        if let Some((sub_id, runtime)) = shutdown_runtime.as_mut() {
            // Keep completion controls available while execution drains. Once
            // producers stop, close admission and terminalize the entire accepted
            // buffer before retiring persistence or publishing ShutdownComplete.
            tokio::select! {
                biased;
                runtime_shutdown = runtime => {
                    let sub_id = sub_id.clone();
                    rx_sub.close();
                    while let Ok(queued) = rx_sub.try_recv() {
                        aborts.cancel_queued(&sess, queued, TurnAbortReason::SessionShutdown).await;
                    }
                    finish_shutdown(&sess, sub_id, runtime_shutdown).await;
                    shutdown_received = true;
                    break;
                }
                received = rx_sub.recv(), if !rx_sub.is_closed() => {
                    if let Ok(queued) = received {
                        if matches!(queued.submission.op,
                            Op::ExecApproval { .. } | Op::PatchApproval { .. }
                            | Op::UserInputAnswer { .. } | Op::RequestPermissionsResponse { .. }
                            | Op::DynamicToolResponse { .. } | Op::ResolveElicitation { .. })
                        {
                            dispatch_submission(Arc::clone(&sess), queued, Some(&mut exec_approval_tail)).await;
                        } else {
                            aborts.cancel_queued(&sess, queued, TurnAbortReason::SessionShutdown).await;
                        }
                    }
                }
            }
            continue;
        }
        // Required publication failure is fatal even without an event consumer.
        // Reuse this loop's teardown owner rather than executing buffered work
        // on a permanently closed stream until somebody next resumes the thread.
        if sess.tx_event.is_closed() {
            break;
        }
        if aborts.tail.is_none()
            && pending.is_none()
            && let Some(queued) = ordered.pop_front()
        {
            let queued: crate::session::QueuedSubmission = queued;
            let cancellable = is_cancellable_preparation(&queued.submission.op);
            pending = Some((
                queued.submission.id.clone(),
                cancellable,
                Box::pin(dispatch_submission(
                    Arc::clone(&sess),
                    queued,
                    None,
                )),
            ));
        }
        let queued = if let Some(tail) = aborts.tail.as_mut() {
            // Ordinary work cannot overtake an interrupt's queued aborts.
            tokio::select! {
                biased;
                _ = sess.tx_event.closed() => break,
                _ = tail => {
                    aborts.tail = None;
                    continue;
                }
                received = rx_sub.recv() => received,
            }
        } else if let Some((_, _, preparation)) = pending.as_mut() {
            tokio::select! {
                biased;
                _ = sess.tx_event.closed() => break,
                should_exit = preparation => {
                    pending = None;
                    if should_exit { shutdown_received = true; break; }
                    continue;
                }
                received = rx_sub.recv() => received,
            }
        } else {
            tokio::select! {
                biased;
                _ = sess.tx_event.closed() => break,
                received = rx_sub.recv() => received,
            }
        };
        let Ok(queued) = queued else {
            break;
        };
        let control = crate::session::is_submission_control(&queued.submission.op);
        if !control {
            ordered.push_back(queued);
            continue;
        }
        if matches!(queued.submission.op, Op::Interrupt | Op::Shutdown) {
            let shutting_down = matches!(queued.submission.op, Op::Shutdown);
            // The session flag is not set until the runtime shutdown below runs.
            let abort_reason = if shutting_down {
                TurnAbortReason::SessionShutdown
            } else {
                TurnAbortReason::Interrupted
            };
            let cancelled_preparation = if shutting_down
                || pending.as_ref().is_some_and(|(_, cancellable, _)| *cancellable)
            {
                pending.take().map(|(id, cancellable, preparation)| {
                    drop(preparation);
                    (id, cancellable)
                })
            } else {
                None
            };
            if !shutting_down {
                // Drop preparation so it cannot install a successor. Claim the
                // active stop before any queued abort is persisted or offered live.
                let span = submission_dispatch_span(&queued.submission);
                interrupt(&sess).instrument(span).await;
            }
            if let Some((id, cancellable)) = cancelled_preparation {
                aborts.cancel(&sess, id, cancellable, abort_reason.clone(), None).await;
            }
            let mut retained = std::collections::VecDeque::new();
            while let Some(deferred) = ordered.pop_front() {
                if shutting_down || is_cancellable_preparation(&deferred.submission.op) {
                    aborts.cancel_queued(&sess, deferred, abort_reason.clone()).await;
                } else {
                    retained.push_back(deferred);
                }
            }
            ordered = retained;
            if !shutting_down {
                continue;
            }
        }
        if matches!(queued.submission.op, Op::Shutdown) {
            let session = Arc::clone(&sess);
            shutdown_runtime = Some((
                queued.submission.id,
                Box::pin(async move { shutdown_session_runtime(&session).await }),
            ));
            continue;
        }
        if dispatch_submission(Arc::clone(&sess), queued, Some(&mut exec_approval_tail)).await {
            shutdown_received = true;
            break;
        }
    }
    // Closing does not drop async-channel's buffered values. Drain them so
    // outstanding acknowledgements and admission permits cannot remain pinned
    // by a caller retaining its sender after shutdown.
    rx_sub.close();
    while let Ok(queued) = rx_sub.try_recv() {
        ordered.push_back(queued);
    }
    // Teardown owns preparation as well as installed tasks, including EOF. The
    // loop exits only for teardown, so these cancellations are shutdowns.
    if let Some((id, cancellable, preparation)) = pending.take() {
        drop(preparation);
        aborts.cancel(&sess, id, cancellable, TurnAbortReason::SessionShutdown, None).await;
    }
    for queued in ordered {
        aborts.cancel_queued(&sess, queued, TurnAbortReason::SessionShutdown).await;
    }
    // If the submission loop exits because the channel closed without an
    // explicit shutdown op, still run session teardown.
    if !shutdown_received {
        let mut runtime = shutdown_session_runtime(&sess).await;
        if let Some(error) = runtime.error.take() {
            warn!(target: "codex_core::session::handlers",
                "session shutdown after submission channel closed: {error}"
            );
        }
        sess.emit_thread_stop_lifecycle().await;
        match shutdown_thread_persistence(&sess, runtime).await {
            Ok(()) => {}
            Err(PersistenceShutdownError::Pending(message)) => {
                warn!(target: "codex_core::session::handlers", "submission channel closed: {message}");
            }
            Err(PersistenceShutdownError::Failed(err)) => {
                warn!(target: "codex_core::session::handlers", "failed to shutdown thread persistence after submission channel closed: {err}");
            }
        }
    }
    // ShutdownComplete can precede accepted late terminal producers. Close only
    // after those owners finish, so listeners drain their ordered final events
    // and can release the runtime even while display clients stay subscribed.
    let event_owner = Arc::clone(&sess);
    tokio::spawn(async move {
        event_owner.terminal_tasks.wait().await;
        event_owner.wait_for_ordered_history_commits().await;
        event_owner.tx_event.close();
    });
    debug!(target: "codex_core::session::handlers", "Agent loop exited");
}

async fn dispatch_submission(
    sess: Arc<Session>,
    queued: crate::session::QueuedSubmission,
    exec_approval_tail: Option<&mut ExecApprovalTail>,
) -> bool {
    let crate::session::QueuedSubmission {
        submission: sub,
        mailbox_admission,
        terminal_cleanup,
        manual_compact,
        preparation_permit: _preparation_permit,
    } = queued;
    let _execution_permit_cleanup = sess
        .services
        .agent_control
        .execution_permit_cleanup(sess.thread_id, &sub.id);
    // Op payloads carry user input, commands and tool results; log metadata only.
    debug!(target: "codex_core::session::handlers", {
        submission.id = sub.id.as_str(),
        codex.op = sub.op.kind(),
        client_user_message_id = ?sub.client_user_message_id,
    }, "Submission"
    );
    let dispatch_span = submission_dispatch_span(&sub);
    async {
        if matches!(&sub.op, Op::UserInput { .. }) {
            // An interrupt cancels startup for the previous preparation. Only a
            // newly admitted request may reopen it; retries inside cancelled
            // work must continue to observe cancellation. The ordered dispatcher
            // drops that preparation before admitting this one.
            let mut token = sess.services.mcp_startup_cancellation_token.lock().await;
            if token.is_cancelled() {
                *token = tokio_util::sync::CancellationToken::new();
            }
        }
        match sub.op {
            Op::Interrupt => {
                interrupt(&sess).await;
                false
            }
            Op::CleanBackgroundTerminals => {
                let result = sess.close_unified_exec_processes().await;
                if let Err(error) = &result {
                    tracing::warn!(target: "codex_core::session::handlers", %error, "background process cleanup remains unconfirmed");
                }
                if let Some(completion) = terminal_cleanup {
                    let _ = completion.send(result);
                }
                false
            }
            op @ Op::UserInput { .. } => {
                user_input_or_turn(&sess, sub.id.clone(), op, sub.client_user_message_id).await;
                false
            }
            Op::ThreadSettings { thread_settings } => {
                update_thread_settings(&sess, sub.id.clone(), thread_settings).await;
                false
            }
            Op::InterAgentCommunication { communication } => {
                inter_agent_communication(&sess, sub.id.clone(), communication, mailbox_admission)
                    .await;
                false
            }
            Op::ExecApproval {
                id: approval_id,
                turn_id,
                decision,
            } => {
                if let Some(tail) = exec_approval_tail {
                    exec_approval(&sess, approval_id, turn_id, decision, tail).await;
                } else {
                    unreachable!("exec approvals are dispatched on the control lane");
                }
                false
            }
            Op::PatchApproval { id, decision } => {
                patch_approval(&sess, id, decision).await;
                false
            }
            Op::UserInputAnswer {
                id,
                call_id,
                response,
            } => {
                request_user_input_response(&sess, id, call_id, response).await;
                false
            }
            Op::RequestPermissionsResponse { id, response } => {
                request_permissions_response(&sess, id, response).await;
                false
            }
            Op::DynamicToolResponse {
                turn_id,
                id,
                response,
            } => {
                dynamic_tool_response(&sess, turn_id, id, response).await;
                false
            }
            Op::Compact => {
                let Some(admission) = manual_compact else {
                    unreachable!("compact submissions carry an admission");
                };
                compact(&sess, sub.id.clone(), &admission).await;
                false
            }
            Op::ThreadRollback {
                num_turns,
                expected_turn_id,
            } => {
                thread_rollback(&sess, sub.id.clone(), num_turns, expected_turn_id.as_deref()).await;
                false
            }
            Op::RunUserShellCommand { command } => {
                run_user_shell_command(&sess, sub.id.clone(), command).await;
                false
            }
            Op::ResolveElicitation {
                server_name,
                request_id,
                decision,
                content,
                meta,
                failure,
            } => {
                resolve_elicitation(
                    &sess,
                    sub.id.clone(),
                    server_name,
                    request_id,
                    decision,
                    content,
                    meta,
                    failure,
                )
                .await;
                false
            }
            Op::Shutdown => shutdown(&sess, sub.id.clone()).await,

            _ => false, // Ignore unknown ops; enum is non_exhaustive to allow extensions.
        }
    }
    .instrument(dispatch_span)
    .await
}

pub(in crate::session) fn submission_dispatch_span(sub: &Submission) -> tracing::Span {
    let op_name = sub.op.kind();
    let span_name = format!("op.dispatch.{op_name}");
    let dispatch_span = info_span!(target: "codex_core::session::handlers",
        "submission_dispatch",
        otel.name = span_name.as_str(),
        submission.id = sub.id.as_str(),
        codex.op = op_name
    );
    if let Some(trace) = sub.trace.as_ref()
        && !set_parent_from_w3c_trace_context(&dispatch_span, trace)
    {
        warn!(target: "codex_core::session::handlers", {
            submission.id = sub.id.as_str(),
        }, "ignoring invalid submission trace carrier"
        );
    }
    dispatch_span
}

pub(super) async fn cancel_preparation(
    sess: &Session,
    id: String,
    reason: TurnAbortReason,
) -> Event {
    let _permit_cleanup = sess
        .services
        .agent_control
        .execution_permit_cleanup(sess.thread_id, &id);
    if let Some((admission, _)) = sess
        .task_start_state
        .lock()
        .await
        .pending_start_only_admissions
        .remove(&id)
    {
        let _ = admission.send(Err(CodexErr::TurnAborted));
    }
    Event {
        id: id.clone(),
        msg: EventMsg::TurnAborted(codex_protocol::protocol::TurnAbortedEvent {
            turn_id: Some(id),
            reason,
            completed_at: None,
            duration_ms: None,
            timing: None,
        }),
    }
}
