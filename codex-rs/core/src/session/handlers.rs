use codex_protocol::error::CodexErr;
use std::time::Duration;

use crate::session::PendingApproval;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use crate::config::Config;
use crate::review_prompts::resolve_review_request;
use crate::session::spawn_review_thread;
use crate::tasks::CompactTask;
use crate::tasks::UserShellCommandMode;
use crate::tasks::UserShellCommandTask;
use crate::tasks::execute_user_shell_command;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::McpServerRefreshConfig;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputResponse;

use crate::context_manager::is_user_turn_boundary;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::mcp::RequestId as ProtocolRequestId;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use serde_json::Value;
use std::sync::Arc;
use tracing::Instrument;
use tracing::warn;

mod shutdown;
mod submission;
mod turn_start;

pub use shutdown::shutdown;
pub(super) use shutdown::shutdown_unpublished_session;
pub(super) use submission::*;
pub use turn_start::update_thread_settings;
pub(super) use turn_start::user_input_or_turn_inner;

pub async fn interrupt(sess: &Arc<Session>) {
    // Claim cancellation before returning to dispatch, but do not make the
    // control loop an observer of the cancellation-resistant finalizer.
    sess.request_task_interrupt().await;
}

pub async fn user_input_or_turn(
    sess: &Arc<Session>,
    sub_id: String,
    op: Op,
    client_user_message_id: Option<String>,
) {
    user_input_or_turn_inner(sess, sub_id, op, client_user_message_id).await;
}

/// Queues an inter-agent message, then lets the shared pending-work scheduler
/// decide whether an idle session should start a regular turn.
async fn inter_agent_communication(
    sess: &Arc<Session>,
    sub_id: String,
    communication: InterAgentCommunication,
    admission: Option<super::MailboxAdmission>,
) {
    let trigger_turn = communication.trigger_turn;
    let (ack, validation_origin, task_message) = match admission {
        Some(admission) => (
            Some(admission.ack),
            admission.validation_origin,
            admission.task_message,
        ),
        None => (None, None, None),
    };
    let followup_wake = task_message.as_ref()
        .and_then(crate::agent::control::MailboxTaskMessage::followup_wake);
    let result = sess
        .input_queue
        .enqueue_mailbox_communication_with_origin(communication, validation_origin, task_message)
        .await;
    let accepted = matches!(&result, Ok(true));
    // Acknowledge queue admission before scheduling a turn, which can itself
    // communicate with other agents. Senders must not wait for turn startup.
    if let Some(ack) = ack {
        let _ = ack.send(result.map(|_| ()));
    }
    if !accepted {
        return;
    }
    crate::agent_communication::emit_agent_communication_receive(&sub_id);
    if trigger_turn && followup_wake.as_ref().is_none_or(|wake| wake.can_start()) {
        sess.maybe_start_turn_for_pending_work_with_sub_id(sub_id)
            .await;
    }
}

pub async fn run_user_shell_command(sess: &Arc<Session>, sub_id: String, command: String) {
    let active_command = command.clone();
    let session = Arc::clone(sess);
    if sess
        .spawn_active_turn_auxiliary(move |turn_context, cancellation_token| async move {
            execute_user_shell_command(
                session,
                turn_context,
                active_command,
                cancellation_token,
                UserShellCommandMode::ActiveTurnAuxiliary,
            )
            .await;
        })
        .await
    {
        return;
    }

    let Some(turn_context) = default_turn_or_report(sess, sub_id, CodexErrorInfo::Other).await else {
        return;
    };
    sess.spawn_task(
        Arc::clone(&turn_context),
        Vec::new(),
        UserShellCommandTask::new(command),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub async fn resolve_elicitation(
    sess: &Arc<Session>,
    sub_id: String,
    server_name: String,
    request_id: ProtocolRequestId,
    decision: codex_protocol::approvals::ElicitationAction,
    content: Option<Value>,
    meta: Option<Value>,
    failure: Option<codex_protocol::approvals::ElicitationReplyFailure>,
) {
    let action = match decision {
        codex_protocol::approvals::ElicitationAction::Accept => ElicitationAction::Accept,
        codex_protocol::approvals::ElicitationAction::Decline => ElicitationAction::Decline,
        codex_protocol::approvals::ElicitationAction::Cancel => ElicitationAction::Cancel,
    };
    let content = match action {
        // Preserve the legacy fallback for clients that only send an action.
        ElicitationAction::Accept => Some(content.unwrap_or_else(|| serde_json::json!({}))),
        ElicitationAction::Decline | ElicitationAction::Cancel => None,
        _ => None,
    };
    let response = ElicitationResponse {
        action,
        content,
        meta,
    };
    let request_id = match request_id {
        ProtocolRequestId::String(value) => {
            rmcp::model::NumberOrString::String(std::sync::Arc::from(value))
        }
        ProtocolRequestId::Integer(value) => rmcp::model::NumberOrString::Number(value),
    };
    let reply = failure.map_or(Ok(response), Err);
    if let Err(err) = sess
        .resolve_elicitation(server_name.clone(), request_id.clone(), reply)
        .await
    {
        warn!(
            error = %err,
            "failed to resolve elicitation request in session"
        );
        // This is a failed reply, not a failure of the active turn. Keep the
        // server error in diagnostics: it can include the user's form content.
        sess.send_event_raw_without_materializing_rollout(Event {
            id: sub_id,
            msg: EventMsg::Warning(WarningEvent {
                message: format!(
                    "Failed to deliver your response to MCP server `{server_name}` for elicitation request `{request_id}`. The request may have expired or the server may have disconnected."
                ),
            }),
        })
        .await;
    }
}

/// Propagate a user's exec approval decision to the session.
/// Also optionally applies an execpolicy amendment.
type ExecApprovalTail = Option<tokio::sync::oneshot::Receiver<()>>;

async fn exec_approval(
    sess: &Arc<Session>,
    approval_id: String,
    turn_id: Option<String>,
    decision: ReviewDecision,
    tail: &mut ExecApprovalTail,
) {
    let Some((originating_turn_id, pending)) = sess
        .take_pending_approval(&approval_id, turn_id.as_deref(), |pending| {
            matches!(pending, PendingApproval::Command { .. })
        })
        .await
    else {
        warn!(approval_id, "no live command approval matches the response");
        return;
    };
    let (approval, decision) = pending.admit_decision(&approval_id, decision);
    if matches!(decision, ReviewDecision::Abort) {
        let _ = sess.abort_turn_if_active(&originating_turn_id, TurnAbortReason::Interrupted).await;
        return;
    }
    let previous = tail.take().and_then(|mut previous| {
        matches!(previous.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty))
            .then_some(previous)
    });
    if previous.is_none() && !matches!(decision, ReviewDecision::ApprovedExecpolicyAmendment { .. }) {
        let _ = approval.send(decision);
        return;
    }
    let event_turn_id = turn_id.unwrap_or(approval_id);
    let (completed, next) = tokio::sync::oneshot::channel();
    *tail = Some(next);
    // Only a claimed live approval can enqueue work. Keep approvals ordered,
    // but let Stop and other controls proceed while durable policy work runs.
    sess.terminal_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            settle_exec_approval(&sess, &event_turn_id, &decision).await;
            let _ = approval.send(decision);
            let _ = completed.send(());
        }
        .in_current_span()
    });
}

async fn settle_exec_approval(sess: &Arc<Session>, event_turn_id: &str, decision: &ReviewDecision) {
    if let ReviewDecision::ApprovedExecpolicyAmendment {
        proposed_execpolicy_amendment,
    } = decision
    {
        match sess
            .persist_execpolicy_amendment(proposed_execpolicy_amendment)
            .await
        {
            Ok(()) => {
                sess.record_execpolicy_amendment_message(
                    event_turn_id,
                    proposed_execpolicy_amendment,
                )
                .await;
            }
            Err(err) => {
                let message = format!("Failed to apply execpolicy amendment: {err}");
                tracing::warn!("{message}");
                let warning = EventMsg::Warning(WarningEvent { message });
                sess.send_event_raw(Event {
                    id: event_turn_id.to_owned(),
                    msg: warning,
                })
                .await;
            }
        }
    }
}

pub async fn patch_approval(sess: &Arc<Session>, id: String, decision: ReviewDecision) {
    let Some((originating_turn_id, PendingApproval::Patch(approval))) = sess
        .take_pending_approval(&id, None, |pending| matches!(pending, PendingApproval::Patch(_)))
        .await
    else {
        warn!(id, "no live patch approval matches the response");
        return;
    };
    match decision {
        ReviewDecision::Abort => {
            let _ = sess.abort_turn_if_active(&originating_turn_id, TurnAbortReason::Interrupted).await;
        }
        ReviewDecision::ApprovedExecpolicyAmendment { .. }
        | ReviewDecision::NetworkPolicyAmendment { .. } => {
            warn!(id, "policy amendments do not apply to patch approval");
            let _ = approval.send(ReviewDecision::Denied);
        }
        ReviewDecision::Approved | ReviewDecision::ApprovedForSession | ReviewDecision::Denied => {
            let _ = approval.send(decision);
        }
    }
}

pub async fn request_user_input_response(
    sess: &Arc<Session>,
    id: String,
    call_id: Option<String>,
    response: RequestUserInputResponse,
) {
    sess.notify_user_input_response_for_request(&id, call_id.as_deref(), response)
        .await;
}

pub async fn request_permissions_response(
    sess: &Arc<Session>,
    id: String,
    response: RequestPermissionsResponse,
) {
    sess.notify_request_permissions_response(&id, response)
        .await;
}

pub async fn dynamic_tool_response(
    sess: &Arc<Session>,
    turn_id: String,
    id: String,
    response: DynamicToolOutcome,
) {
    sess.notify_dynamic_tool_response(&turn_id, &id, response)
        .await;
}

pub async fn refresh_mcp_servers(sess: &Arc<Session>, refresh_config: McpServerRefreshConfig) {
    let mut guard = sess.pending_mcp_server_refresh_config.lock().await;
    *guard = Some(Arc::new(refresh_config));
}

pub async fn reload_user_config(sess: &Arc<Session>) {
    sess.reload_user_config_layer().await;
}

async fn cancel_queued_preparation(
    sess: &Session,
    id: String,
    emit_aborted: bool,
    reason: TurnAbortReason,
) {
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
    if emit_aborted {
        sess.send_event_raw(Event {
            id: id.clone(),
            msg: EventMsg::TurnAborted(codex_protocol::protocol::TurnAbortedEvent {
                turn_id: Some(id),
                reason,
                completed_at: None,
                duration_ms: None,
                timing: None,
            }),
        })
        .await;
    }
}

async fn compact(
    sess: &Arc<Session>,
    sub_id: String,
    admission: &super::ManualCompactAdmission,
) {
    let result = if admission.is_cancelled() {
        Err(CodexErr::TurnAborted)
    } else {
        match sess.new_default_turn_with_sub_id(sub_id.clone()).await {
            Ok(turn_context) => sess
                .spawn_replacing_task(turn_context, Vec::new(), CompactTask, Some(admission))
                .await,
            Err(error) => {
                if !admission.is_cancelled() {
                    sess.send_event_raw_without_materializing_rollout(Event {
                        id: sub_id.clone(),
                        msg: EventMsg::Error(error.to_error_event(None)),
                    })
                    .await;
                }
                Err(error)
            }
        }
    };
    if let Err(error) = result {
        let reason = if admission.is_cancelled() {
            TurnAbortReason::Interrupted
        } else if sess.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
            TurnAbortReason::SessionShutdown
        } else {
            warn!(%error, turn_id = %sub_id, "manual compaction was not installed");
            TurnAbortReason::InternalError
        };
        cancel_queued_preparation(sess, sub_id, true, reason).await;
    }
}

pub async fn thread_rollback(sess: &Arc<Session>, sub_id: String, num_turns: u32) {
    if num_turns == 0 {
        sess.send_event_raw(Event {
            id: sub_id,
            msg: EventMsg::Error(ErrorEvent {
                message: "num_turns must be >= 1".to_string(),
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }

    // Automatic idle work can start outside the submission loop. Keep admission
    // through snapshot loading and transfer it to the cancellation-shielded commit.
    let Ok(task_start_permit) = Arc::clone(&sess.task_start_gate).acquire_owned().await else {
        unreachable!("session-owned task-start semaphore is never closed");
    };
    let has_active_turn = { sess.active_turn.lock().await.is_some() };
    if has_active_turn {
        drop(task_start_permit);
        sess.send_event_raw(Event {
            id: sub_id,
            msg: EventMsg::Error(ErrorEvent {
                message: "Cannot rollback while a turn is in progress.".to_string(),
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }

    let Some(turn_context) =
        default_turn_or_report(sess, sub_id, CodexErrorInfo::ThreadRollbackFailed).await
    else {
        return;
    };
    let live_thread = sess.live_thread();
    if let Err(err) = live_thread.flush().await {
        drop(task_start_permit);
        sess.send_event_raw(Event {
            id: turn_context.sub_id.clone(),
            msg: EventMsg::Error(ErrorEvent {
                message: format!("failed to flush thread persistence for rollback replay: {err}"),
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }

    let stored_history = match live_thread.load_history(/*include_archived*/ false).await {
        Ok(history) => history,
        Err(err) => {
            drop(task_start_permit);
            sess.send_event_raw(Event {
                id: turn_context.sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: format!("failed to load thread history for rollback replay: {err}"),
                    codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
                }),
            })
            .await;
            return;
        }
    };

    let rollback_event = ThreadRolledBackEvent { num_turns };
    let rollback_msg = EventMsg::ThreadRolledBack(rollback_event.clone());
    let replay_items = stored_history
        .items
        .into_iter()
        .chain(std::iter::once(RolloutItem::EventMsg(rollback_msg.clone())))
        .collect::<Vec<_>>();
    if let Err(err) = sess
        .commit_rollback_history(
            &turn_context,
            replay_items,
            rollback_msg.clone(),
            task_start_permit,
        )
        .await
    {
        sess.send_event_raw(Event {
            id: turn_context.sub_id.clone(),
            msg: EventMsg::Error(ErrorEvent {
                message: format!(
                    "failed to commit rollback marker; no rollback success was published: {err}"
                ),
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }
    sess.deliver_event_raw(Event {
        id: turn_context.sub_id.clone(),
        msg: rollback_msg,
    })
    .await;
}

pub(super) const TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

async fn default_turn_or_report(
    sess: &Arc<Session>,
    sub_id: String,
    error_info: CodexErrorInfo,
) -> Option<Arc<TurnContext>> {
    match sess.new_default_turn_with_sub_id(sub_id.clone()).await {
        Ok(turn) => Some(turn),
        Err(error) => {
            sess.send_event_raw(Event {
                id: sub_id,
                msg: EventMsg::Error(ErrorEvent {
                    message: error.to_string(),
                    codex_error_info: Some(error_info),
                }),
            })
            .await;
            None
        }
    }
}

pub async fn review(
    sess: &Arc<Session>,
    config: &Arc<Config>,
    sub_id: String,
    review_request: ReviewRequest,
) {
    let Some(turn_context) =
        default_turn_or_report(sess, sub_id.clone(), CodexErrorInfo::Other).await
    else {
        return;
    };
    sess.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
        .await;
    sess.refresh_mcp_servers_if_requested(&turn_context).await;
    let cwd = turn_context.cwd().clone();
    // Base-branch resolution runs Git and reads repository metadata. The worker owns
    // only its inputs, so dropping this handler cannot start a review after cancellation.
    let resolved =
        tokio::task::spawn_blocking(move || resolve_review_request(review_request, &cwd))
            .await
            .map_err(|error| anyhow::anyhow!("review request resolution task failed: {error}"))
            .and_then(|result| result);
    match resolved {
        Ok(resolved) => {
            // Review model selection has no fallback; report a failure instead of
            // leaving the client waiting for a review that never starts.
            if let Err(err) = spawn_review_thread(
                Arc::clone(sess),
                Arc::clone(config),
                turn_context.clone(),
                sub_id,
                resolved,
            )
            .await
            {
                sess.send_event(
                    &turn_context,
                    EventMsg::Error(err.to_error_event(Some("review could not start".to_string()))),
                )
                .await;
            }
        }
        Err(err) => {
            let event = Event {
                id: sub_id,
                msg: EventMsg::Error(ErrorEvent {
                    message: err.to_string(),
                    codex_error_info: Some(CodexErrorInfo::Other),
                }),
            };
            sess.send_event(&turn_context, event.msg).await;
        }
    }
}
