use async_channel::Receiver;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::Submission;
use std::time::Duration;
use tracing::Instrument;
use tracing::info_span;

use crate::session::PendingApproval;
use crate::session::SteerInputError;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::session::SessionSettingsUpdate;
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
use codex_protocol::protocol::ThreadSettingsOverrides;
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
use tracing::debug;
use tracing::info;
use tracing::warn;

use super::input_receipts::UserInputIdentity;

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

pub async fn update_thread_settings(
    sess: &Arc<Session>,
    sub_id: String,
    thread_settings: ThreadSettingsOverrides,
) {
    let updates = thread_settings_update(thread_settings);
    match sess.update_settings_durable(&updates).await {
        Ok(msg) => {
            sess.select_reasoning_effort_for_unsampled_turn().await;
            let event = Event { id: sub_id, msg };
            sess.send_event_raw_with_persistence(event, /*persist*/ false)
                .await;
        }
        Err(err) => {
            let codex_error_info = match &err {
                super::ThreadSettingsUpdateError::Invalid(_) => CodexErrorInfo::BadRequest,
                super::ThreadSettingsUpdateError::Persistence(_) => {
                    CodexErrorInfo::InternalServerError
                }
            };
            // This error settles the settings request, not the current
            // turn. Rollout records do not retain the submission ID.
            sess.send_event_raw_with_persistence(
                Event {
                    id: sub_id,
                    msg: EventMsg::Error(ErrorEvent {
                        message: err.to_string(),
                        codex_error_info: Some(codex_error_info),
                    }),
                },
                /*persist*/ false,
            )
            .await;
        }
    }
}

fn thread_settings_update(
    thread_settings: ThreadSettingsOverrides,
) -> SessionSettingsUpdate {
    let ThreadSettingsOverrides {
        open_remote_project: _,
        cwd,
        workspace_roots,
        profile_workspace_roots,
        approval_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        effort,
        summary,
        service_tier,
        personality,
    } = thread_settings;
    SessionSettingsUpdate {
        cwd,
        workspace_roots,
        profile_workspace_roots,
        approval_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        reasoning_effort: effort,
        reasoning_summary: summary,
        service_tier,
        personality,
        ..Default::default()
    }
}

/// Preparation owns the acknowledgement after it leaves the pending map.
/// Cancelling that future must reject the start rather than drop its reply.
struct TurnStartAdmission(
    Option<tokio::sync::oneshot::Sender<CodexResult<()>>>,
    tokio_util::sync::CancellationToken,
);

impl TurnStartAdmission {
    fn send(mut self, result: CodexResult<()>) -> Result<(), CodexResult<()>> {
        // Only `send` and `Drop` take the sender, so it is present here.
        match self.0.take() {
            Some(sender) => sender.send(result),
            None => Err(result),
        }
    }
}

impl Drop for TurnStartAdmission {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(Err(CodexErr::TurnAborted));
        }
    }
}

pub(super) async fn user_input_or_turn_inner(
    sess: &Arc<Session>,
    sub_id: String,
    op: Op,
    client_user_message_id: Option<String>,
) {
    let Op::UserInput {
        items,
        final_output_json_schema,
        allow_no_prose,
        responsesapi_client_metadata,
        additional_context,
        thread_settings,
    } = op
    else {
        unreachable!();
    };

    // App-server turn/start submissions register a one-shot admission before
    // enqueueing. Holding this guard through task installation makes the
    // active-turn check and the reserved-ID start one atomic admission.
    let Ok(task_start_permit) = sess.task_start_gate.acquire().await else {
        unreachable!("session-owned task-start semaphore is never closed");
    };
    let mut start_only_admission = {
        let mut task_start = sess.task_start_state.lock().await;
        match task_start.pending_start_only_admissions.remove(&sub_id) {
            Some((admission, cancellation)) => Some((
                task_start_permit,
                TurnStartAdmission(Some(admission), cancellation),
            )),
            None => {
                drop(task_start_permit);
                None
            }
        }
    };
    if start_only_admission.as_ref().is_some_and(|(_, admission)| admission.1.is_cancelled()) {
        if let Some((permit, admission)) = start_only_admission.take() {
            drop(permit);
            let _ = admission.send(Err(CodexErr::TurnAborted));
        }
        return;
    }
    if start_only_admission.is_some() && sess.active_turn.lock().await.is_some() {
        if let Some((task_start_permit, admission)) = start_only_admission.take() {
            drop(task_start_permit);
            let _ = admission.send(Err(CodexErr::InvalidRequest(
                "a turn is already active".to_string(),
            )));
        }
        return;
    }

    let final_output_json_schema = match final_output_json_schema
        .map(super::turn_context::PreparedOutputSchema::prepare)
        .transpose()
    {
        Ok(schema) => Some(schema),
        Err(message) => {
            let error = CodexErr::InvalidRequest(message);
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            } else {
                sess.send_event_raw_without_materializing_rollout(Event {
                    id: sub_id,
                    msg: EventMsg::Error(error.to_error_event(None)),
                })
                .await;
            }
            return;
        }
    };
    let open_project = thread_settings.open_remote_project;
    if open_project {
        // Check under the same start gate as task installation. Never rebase
        // existing conversation history onto a different project's files.
        let fresh_root = {
            let state = sess.state.lock().await;
            !state.session_configuration.session_source.is_non_root_agent()
                && !state.history.raw_items().iter().any(is_user_turn_boundary)
        };
        if !fresh_root || start_only_admission.is_none() {
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(CodexErr::InvalidRequest(
                    "Send /project as the first message in a new chat. This chat has not moved.".into(),
                )));
            }
            return;
        }
    }
    let emit_thread_settings_applied = thread_settings != ThreadSettingsOverrides::default();
    let updates = if emit_thread_settings_applied {
        thread_settings_update(thread_settings)
    } else {
        SessionSettingsUpdate::default()
    };
    let mut session_configuration = match sess.apply_turn_settings(&sub_id, &updates).await {
        Ok(session_configuration) => session_configuration,
        Err(err) => {
            // apply_turn_settings already emits the error event.
            if let Some((task_start_permit, admission)) = start_only_admission.take() {
                drop(task_start_permit);
                let _ = admission.send(Err(err));
            }
            return;
        }
    };
    let initial_settings_persisted = match sess
        .persist_thread_settings_snapshot_if_unmaterialized()
        .await
    {
        Ok(persisted) => persisted,
        Err(err) => {
            let message = format!("failed to persist initial thread settings: {err}");
            sess.send_event_raw_without_materializing_rollout(Event {
                id: sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: message.clone(),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
            })
            .await;
            if let Some((task_start_permit, admission)) = start_only_admission.take() {
                drop(task_start_permit);
                let _ = admission.send(Err(CodexErr::Fatal(message)));
            }
            return;
        }
    };
    if emit_thread_settings_applied {
        sess.send_event_raw_with_persistence(
            Event {
                id: sub_id.clone(),
                msg: sess.thread_settings_applied_event().await,
            },
            !initial_settings_persisted,
        )
        .await;
    }
    let items = if start_only_admission.is_some() {
        items
    } else {
        match sess
            .steer_input(
                items,
                additional_context.clone(),
                /*expected_turn_id*/ None,
                client_user_message_id.clone(),
                responsesapi_client_metadata.clone(),
            )
            .await
        {
            Ok(_) => return,
            Err(SteerInputError::NoActiveTurn(items)) => items,
            Err(err) => {
                sess.send_event_raw(Event {
                    id: sub_id,
                    msg: EventMsg::Error(err.to_error_event()),
                })
                .await;
                return;
            }
        }
    };

    // A fresh top-level user turn gets a new launch scope. Child input and
    // resumed/internal contexts keep the captured root turn and shared ledger
    // unless an admitted turn start adopts their root's current turn for a
    // follow-up sent under it.
    if !session_configuration.session_source.is_non_root_agent() {
        session_configuration.validation_root_turn = Some((sess.thread_id().to_string(), sub_id.clone()));
        session_configuration.validation_attempts.clear();
    }

    let current_context = match sess
        .new_turn_from_configuration(
            sub_id.clone(),
            session_configuration,
            final_output_json_schema,
        )
        .await
    {
        Ok(context) => context,
        Err(error) => {
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            } else {
                sess.send_event_raw_without_materializing_rollout(Event {
                    id: sub_id,
                    msg: EventMsg::Error(error.to_error_event(None)),
                })
                .await;
            }
            return;
        }
    };
    sess.maybe_emit_model_warnings_for_turn(current_context.as_ref())
        .await;
    if open_project {
        current_context.extension_data.insert(super::turn::OpenedRemoteProject);
    }
    if allow_no_prose && current_context.final_output_json_schema.is_none() {
        current_context
            .extension_data
            .insert(super::turn::NoProseAuthorization);
    }
    if let Some(responsesapi_client_metadata) = responsesapi_client_metadata {
        current_context
            .turn_metadata_state
            .set_responsesapi_client_metadata(responsesapi_client_metadata);
    }
    // Prompt telemetry is emitted only after UserPromptSubmit inspection accepts the
    // input (session/turn.rs inspect_inputs), so rejected prompts are never exported.
    sess.refresh_mcp_servers_if_requested(&current_context)
        .await;
    let additional_context = match sess
        .recoverable_additional_context(additional_context)
        .await
    {
        Ok(values) => values,
        Err(error) => {
            sess.send_event_raw(Event {
                id: sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: error.to_string(),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
            })
            .await;
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            }
            return;
        }
    };
    let receipt = if start_only_admission
        .as_ref()
        .is_some_and(|(_, admission)| !admission.1.is_cancelled())
    {
        match sess
            .accept_start_receipt(&sub_id, client_user_message_id.as_deref(), &items, &additional_context)
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                if let Some((permit, admission)) = start_only_admission.take() {
                    drop(permit);
                    let _ = admission.send(Err(error));
                }
                return;
            }
        }
    } else {
        None
    };
    let start_fence = start_only_admission.as_ref().map(|(_, admission)| super::input_queue::StartInputFence {
        turn_id: sub_id.clone(), cancellation: admission.1.clone(),
    });
    let mut task_input = vec![TurnInput::AdditionalContext { values: additional_context, start_fence: start_fence.clone() }];
    if !items.is_empty() {
        task_input.push(TurnInput::UserInput {
            content: items,
            identity: match receipt {
                Some(receipt) => UserInputIdentity::Receipted(receipt),
                None => UserInputIdentity::Unreceipted(client_user_message_id),
            },
            start_fence,
        });
    }
    if let Some((task_start_permit, admission)) = start_only_admission.take() {
        if admission.1.is_cancelled() {
            drop(task_start_permit);
            let _ = admission.send(Err(CodexErr::TurnAborted));
            return;
        }
        let result = sess
            .start_task_with_admission(
                &task_start_permit,
                current_context,
                task_input,
                crate::tasks::RegularTask::new(),
            )
            .await;
        drop(task_start_permit);
        let _ = admission.send(result);
    } else {
        sess.spawn_task(
            current_context,
            task_input,
            crate::tasks::RegularTask::new(),
        )
        .await;
    }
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

async fn cancel_startup_work(sess: &Arc<Session>) {
    sess.startup_timing.record_session_cancellation();
    sess.startup_cancellation.cancel();
    if let Some(startup_prewarm) = sess.take_session_startup_prewarm().await {
        startup_prewarm.abort().await;
    }
    if let Some(startup_transport) = sess.take_session_startup_transport().await {
        startup_transport.abort().await;
    }
}

pub(super) async fn shutdown_unpublished_session(sess: &Arc<Session>) {
    cancel_startup_work(sess).await;
    sess.services.turn_environments.shutdown();
    // Independent services drain concurrently: a blocked snapshot write must
    // not keep a speculative socket, code-mode lease or MCP client alive.
    let (_, processes, code_mode, _) = tokio::join!(
        sess.services.turn_environments.finish_shutdown(),
        sess.services.unified_exec_manager.terminate_all_processes(),
        sess.services.code_mode_service.shutdown(),
        sess.services.shutdown_mcp_managers(),
    );
    if let Err(error) = processes {
        warn!(%error, "unpublished process cleanup remains unconfirmed");
    }
    if let Err(error) = code_mode {
        warn!(%error, "failed to close unpublished code-mode session");
    }
}

/// Handoff from the bounded runtime observer to the retained persistence owner.
struct RuntimeShutdown {
    error: Option<CodexErr>,
    observation: super::ShutdownObservation,
    abort: Result<Option<tokio::task::JoinHandle<()>>, String>,
    services: ShutdownServicesObservation,
    snapshot_pending: bool,
    tool_history_flush_timed_out: bool,
}

struct ShutdownServices {
    processes: Result<(), String>,
    code_mode: Result<(), String>,
}

enum ShutdownServicesObservation {
    Complete(Result<ShutdownServices, String>),
    Pending(tokio::task::JoinHandle<ShutdownServices>),
}

const TERMINAL_SHUTDOWN_PENDING: &str =
    "turn finalization did not complete before the shutdown deadline; accepted history writes remain owned, but durability is unconfirmed";
const PERSISTENCE_SHUTDOWN_PENDING: &str =
    "thread persistence shutdown remains owned and pending; durability is unconfirmed";

async fn shutdown_session_runtime(sess: &Arc<Session>) -> RuntimeShutdown {
    sess.services.model_client.retire_transport_cache();
    let terminal_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let admission_incomplete = tokio::time::timeout_at(terminal_deadline, sess.begin_shutdown())
        .await
        .is_err();
    sess.startup_cancellation.cancel();
    let startup = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move { cancel_startup_work(&sess).await }
    });
    // The abort waiter and finalizer keep their own session ownership when the
    // shutdown observation expires. Accepted writes must not be cancelled.
    let mut abort = sess.terminal_tasks.spawn({
        let sess = Arc::clone(sess);
        async move { sess.abort_all_tasks(TurnAbortReason::SessionShutdown).await }
    });
    let abort = match tokio::time::timeout_at(terminal_deadline, &mut abort).await {
        Ok(Ok(())) => Ok(None),
        Ok(Err(error)) => Err(format!("shutdown abort task failed: {error}")),
        Err(_) => Ok(Some(abort)),
    };
    sess.services.turn_environments.shutdown();
    sess.terminal_tasks.close();
    let terminal_incomplete = tokio::time::timeout_at(terminal_deadline, async {
        sess.terminal_tasks.wait().await;
        sess.wait_for_ordered_history_commits().await;
    })
    .await
    .is_err();
    let terminal_pending =
        admission_incomplete || matches!(&abort, Ok(Some(_))) || terminal_incomplete;
    if terminal_pending {
        warn!("timed out waiting for turn terminal finalization during session shutdown");
    }
    // Match unpublished cleanup only after the admission/producer barrier has
    // actually drained. On uncertain finalization retain the conservative order.
    let conservative_order = terminal_pending || abort.is_err();
    let mut snapshot_pending = if conservative_order {
        tokio::time::timeout_at(
            terminal_deadline,
            sess.services.turn_environments.finish_shutdown(),
        )
        .await
        .is_err()
    } else {
        false
    };
    // Keep ownership of non-cancellation-safe shutdown operations after the
    // observer's deadline. Retirement joins this exact task before proceeding.
    let mut services = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            let mcp_shutdown = async {
                // Managers are the startup work's dependency; the command and
                // code-mode shutdowns do not need to wait for startup cleanup.
                let startup_result = startup.await;
                sess.services.shutdown_mcp_managers().await;
                startup_result
            };
            let (processes, code_mode, startup_result) = if conservative_order {
                let processes = sess.services.unified_exec_manager.terminate_all_processes().await;
                let code_mode = sess.services.code_mode_service.shutdown().await;
                (processes, code_mode, mcp_shutdown.await)
            } else {
                tokio::join!(
                    sess.services.unified_exec_manager.terminate_all_processes(),
                    sess.services.code_mode_service.shutdown(),
                    mcp_shutdown,
                )
            };
            let code_mode = code_mode.map_err(|error| format!("failed to shutdown code mode session: {error}"));
            let code_mode = match (startup_result, code_mode) {
                (Ok(()), result) => result,
                (Err(error), Ok(())) => Err(format!("startup cleanup task failed: {error}")),
                (Err(error), Err(code_mode)) => Err(format!("startup cleanup task failed: {error}; {code_mode}")),
            };
            ShutdownServices { processes, code_mode }
        }
    });
    let service_observation = tokio::time::timeout_at(terminal_deadline, &mut services);
    let observed = if conservative_order {
        service_observation.await
    } else {
        let (observed, snapshot) = tokio::join!(
            service_observation,
            tokio::time::timeout_at(terminal_deadline, sess.services.turn_environments.finish_shutdown()),
        );
        snapshot_pending = snapshot.is_err();
        observed
    };
    let services = match observed {
        Ok(result) => ShutdownServicesObservation::Complete(
            result.map_err(|error| format!("runtime cleanup task failed: {error}")),
        ),
        Err(_) => ShutdownServicesObservation::Pending(services),
    };
    if snapshot_pending {
        warn!("timed out waiting for remote snapshot cleanup during session shutdown");
    }
    // Accepted cleanup can remain owned and pending; do not turn that into a
    // confirmed shutdown merely because the final checkpoint can be flushed.
    let tool_history_flush = tokio::time::timeout(
        TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT,
        sess.flush_tool_history_persistence(),
    )
    .await;
    let tool_history_flush_timed_out = tool_history_flush.is_err();
    let persistence_error = match tool_history_flush {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(_) => Some(CodexErr::Fatal(
            "timed out flushing completed-tool history during shutdown; durability remains pending"
                .to_string(),
        )),
    };
    let mut failures = Vec::new();
    if let Err(error) = &abort {
        failures.push(error.clone());
    }
    let process_failure = match &services {
        ShutdownServicesObservation::Complete(Ok(cleanup)) => {
            failures.extend(cleanup.code_mode.as_ref().err().cloned());
            cleanup.processes.as_ref().err().cloned()
        }
        ShutdownServicesObservation::Complete(Err(error)) => {
            failures.push(error.clone());
            None
        }
        ShutdownServicesObservation::Pending(_) => None,
    };
    let observation = if !failures.is_empty() {
        super::ShutdownObservation::Failed(failures.join("; "))
    } else if terminal_pending {
        super::ShutdownObservation::Pending(TERMINAL_SHUTDOWN_PENDING)
    } else if process_failure.is_some() {
        super::ShutdownObservation::Pending("initial process cleanup failed; the retained owner will retry")
    } else if matches!(&services, ShutdownServicesObservation::Pending(_)) {
        super::ShutdownObservation::Pending("runtime service cleanup remains owned and pending")
    } else if snapshot_pending {
        super::ShutdownObservation::Pending("remote snapshot cleanup remains pending")
    } else if tool_history_flush_timed_out {
        super::ShutdownObservation::Pending(PERSISTENCE_SHUTDOWN_PENDING)
    } else {
        super::ShutdownObservation::Complete
    };
    let error = persistence_error.or_else(|| match &observation {
        super::ShutdownObservation::Failed(error) => Some(CodexErr::Fatal(error.clone())),
        super::ShutdownObservation::Pending(message) if terminal_pending => {
            Some(CodexErr::Fatal((*message).to_string()))
        }
        _ => process_failure.map(CodexErr::Fatal),
    });
    RuntimeShutdown {
        error,
        observation,
        abort,
        services,
        snapshot_pending,
        tool_history_flush_timed_out,
    }
}

async fn shutdown_thread_persistence(
    sess: &Arc<Session>,
    runtime: RuntimeShutdown,
) -> Result<(), String> {
    let RuntimeShutdown {
        mut observation,
        abort,
        services,
        snapshot_pending,
        tool_history_flush_timed_out,
        ..
    } = runtime;
    let live_thread = sess.live_thread().clone();
    // Never close the writer underneath accepted commits. This owner must be
    // outside terminal_tasks: it waits for that tracker itself to drain.
    let owner = sess.persistence_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            // The bounded runtime observer may have timed out acquiring the
            // admission gate. Join it here before the last producer drain.
            sess.begin_shutdown().await;
            // TaskTracker quiescence does not prove that the abort task ran
            // successfully. Join the exact handle left by the observer.
            let abort_result = match abort {
                Ok(Some(abort)) => abort.await.map_err(|error| {
                    format!("shutdown abort task failed: {error}")
                }),
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = abort_result {
                // We cannot prove the turn was stopped; do not close its writer.
                *sess.persistence_retirement_result.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(error.clone()));
                return Err(error);
            }
            sess.terminal_tasks.wait().await;
            sess.request_capture_tasks.close();
            sess.request_capture_tasks.wait().await;
            sess.wait_for_ordered_history_commits().await;
            let cleanup = match services {
                ShutdownServicesObservation::Complete(result) => result,
                ShutdownServicesObservation::Pending(task) => task
                    .await
                    .map_err(|error| format!("runtime cleanup task failed: {error}")),
            };
            let runtime_failure = match cleanup {
                Ok(ShutdownServices { processes, code_mode }) => {
                    if let Err(error) = processes {
                        warn!(%error, "initial process cleanup failed; the retained owner will reconcile it");
                    }
                    code_mode.err()
                }
                Err(error) => Some(error),
            };
            let mut snapshot_pending = snapshot_pending;
            let mut background_append_result = None;
            let mut history_retired = false;
            let mut rollout_checkpointed = false;
            let mut rollout_materialized = false;
            let mut retry_delay = Duration::from_secs(1);
            loop {
                // A returned shutdown error is not process-tree confirmation.
                // Keep the writer and resource locks fenced while the same
                // retained process owners reconcile a failed termination.
                if let Err(error) = sess.services.unified_exec_manager.terminate_all_processes().await {
                    warn!(%error, "owned process cleanup remains unconfirmed; retaining thread persistence");
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    continue;
                }
                if snapshot_pending {
                    sess.services.turn_environments.finish_shutdown().await;
                    snapshot_pending = false;
                }
                // A native cleanup receipt says nothing about the canonical
                // command End. Wait for the ordered append, not the shared tool
                // completion memo or either live event send.
                if background_append_result.is_none() {
                    background_append_result = Some(
                        sess.services.unified_exec_manager.wait_for_background_terminal_appends().await,
                    );
                }
                // Do not close the thread writer while a retryable history
                // checkpoint can still require its durable rollout barrier.
                let history = if history_retired {
                    Ok(())
                } else {
                    sess.tool_history_persistence.shutdown().await
                        .map_err(|error| format!("completed-tool history checkpoint failed: {error}"))
                };
                history_retired = history.is_ok();
                let writer_retirement = async {
                    history?;
                    let thread = &live_thread;
                    if !rollout_materialized
                        && sess.materialize_rollout_on_shutdown.load(std::sync::atomic::Ordering::Acquire)
                    {
                        sess.try_ensure_rollout_materialized().await
                            .map_err(|error| format!("failed to materialize rollout on agent shutdown: {error}"))?;
                        rollout_materialized = true;
                    }
                    if !rollout_checkpointed
                        && matches!(background_append_result.as_ref(), Some(Ok(())))
                    {
                        // The canonical append acknowledges acceptance, not stable
                        // storage. Flush it before retiring the real writer.
                        sess.flush_rollout_with_durability(/*durable*/ true).await
                            .map_err(|error| format!("final rollout checkpoint failed: {error}"))?;
                        rollout_checkpointed = true;
                    }
                    thread.shutdown().await.map_err(|error| error.to_string())
                }.await;
                if writer_retirement.is_ok() {
                    let storage_ownership = sess._storage_ownership.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    drop(storage_ownership);
                }
                let append_result = background_append_result.as_ref()
                    .unwrap_or_else(|| unreachable!("background terminal append wait precedes writer retirement"));
                let is_retired = writer_retirement.is_ok();
                let result = match (append_result, writer_retirement) {
                    (Err(append), Err(writer)) => Err(format!("{append}; {writer}")),
                    (Err(append), Ok(())) => Err(append.clone()),
                    (Ok(()), result) => result,
                };
                if is_retired {
                    // Writer shutdown cannot recover a missing append or
                    // erase a genuine runtime cleanup failure.
                    let result = match (result, runtime_failure.as_ref()) {
                        (Ok(()), Some(error)) => Err(error.clone()),
                        (Err(error), Some(runtime)) => Err(format!("{runtime}; {error}")),
                        (result, None) => result,
                    };
                    let result = if result.is_ok() {
                        match sess.rollout_durability_error.lock().await.as_ref() {
                            Some(error) => Err(format!("session persistence unconfirmed: {error}")),
                            None => Ok(()),
                        }
                    } else {
                        result
                    };
                    if result.is_ok() {
                        // Only a positive producer/append/writer receipt releases
                        // the generation's session resource locks.
                        sess.services.agent_control.registry().resource_locks.release_session(&sess);
                    }
                    *sess.persistence_retirement_result.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
                    return result;
                }
                *sess.persistence_retirement_result.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
                if let Err(error) = result {
                    warn!(%error, "owned thread persistence shutdown failed; retaining ownership for retry");
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
            }
        }
    });
    sess.persistence_tasks.close();
    // Retirement queues behind a history flush that already timed out; waiting
    // on that same stalled writer again only delays the pending report. The
    // owner keeps running either way and drain waiters still observe it.
    let store_observation = |observation| {
        *sess.shutdown_observation.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observation);
    };
    // Preserve the handoff before later event delivery, even if the session
    // loop fails after the retained owner starts.
    store_observation(observation.clone());
    let timeout = if tool_history_flush_timed_out {
        Duration::ZERO
    } else {
        TOOL_HISTORY_SHUTDOWN_FLUSH_TIMEOUT
    };
    let result = match tokio::time::timeout(timeout, owner).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            let error = format!("thread persistence shutdown owner failed: {error}");
            observation = super::ShutdownObservation::Failed(error.clone());
            Err(error)
        }
        Err(_) => {
            if matches!(observation, super::ShutdownObservation::Complete) {
                observation = super::ShutdownObservation::Pending(PERSISTENCE_SHUTDOWN_PENDING);
            }
            Err(PERSISTENCE_SHUTDOWN_PENDING.to_string())
        }
    };
    store_observation(observation);
    result
}

pub async fn shutdown(sess: &Arc<Session>, sub_id: String) -> bool {
    let runtime = shutdown_session_runtime(sess).await;
    finish_shutdown(sess, sub_id, runtime).await
}

async fn finish_shutdown(sess: &Arc<Session>, sub_id: String, mut runtime: RuntimeShutdown) -> bool {
    if let Some(error) = runtime.error.take() {
        sess.send_event_raw(Event {
            id: sub_id.clone(),
            msg: EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
        })
        .await;
    }
    info!("Shutting down Codex instance");
    let turn_count = {
        let state = sess.state.lock().await;
        state
            .history
            .raw_items()
            .iter()
            .filter(|item| is_user_turn_boundary(item))
            .count()
    };
    sess.services.session_telemetry.counter(
        "codex.conversation.turn.count",
        i64::try_from(turn_count).unwrap_or(0),
        &[],
    );

    sess.emit_thread_stop_lifecycle().await;

    // Gracefully flush and shutdown thread persistence on session end so later
    // durable-state reads do not race with the background writer.
    if let Err(e) = shutdown_thread_persistence(sess, runtime).await {
        warn!("failed to shutdown thread persistence: {e}");
        let event = Event {
            id: sub_id.clone(),
            msg: EventMsg::Error(ErrorEvent {
                message: format!("Failed to confirm thread persistence shutdown: {e}"),
                codex_error_info: Some(CodexErrorInfo::Other),
            }),
        };
        sess.send_event_raw(event).await;
    }

    let event = Event {
        id: sub_id,
        msg: EventMsg::ShutdownComplete,
    };
    sess.deliver_event_raw(event).await;
    true
}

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

pub(super) async fn submission_loop(
    sess: Arc<Session>,
    config: Arc<Config>,
    rx_sub: Receiver<super::QueuedSubmission>,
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
                        let cancellable = matches!(queued.submission.op, Op::UserInput { .. } | Op::Review { .. } | Op::Compact);
                        cancel_queued_preparation(&sess, queued.submission.id, cancellable, TurnAbortReason::SessionShutdown).await;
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
                            dispatch_submission(Arc::clone(&sess), Arc::clone(&config), queued, Some(&mut exec_approval_tail)).await;
                        } else {
                            let cancellable = matches!(queued.submission.op, Op::UserInput { .. } | Op::Review { .. } | Op::Compact);
                            cancel_queued_preparation(&sess, queued.submission.id, cancellable, TurnAbortReason::SessionShutdown).await;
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
        if pending.is_none()
            && let Some(queued) = ordered.pop_front()
        {
            let queued: super::QueuedSubmission = queued;
            let cancellable = matches!(
                queued.submission.op,
                Op::UserInput { .. } | Op::Review { .. } | Op::Compact
            );
            pending = Some((
                queued.submission.id.clone(),
                cancellable,
                Box::pin(dispatch_submission(
                    Arc::clone(&sess),
                    Arc::clone(&config),
                    queued,
                    None,
                )),
            ));
        }
        let queued = if let Some((_, _, preparation)) = pending.as_mut() {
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
        let control = super::is_submission_control(&queued.submission.op);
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
                cancel_queued_preparation(&sess, id, cancellable, abort_reason.clone()).await;
            }
            let mut retained = std::collections::VecDeque::new();
            while let Some(deferred) = ordered.pop_front() {
                let cancellable = matches!(
                    deferred.submission.op,
                    Op::UserInput { .. } | Op::Review { .. } | Op::Compact
                );
                if shutting_down || cancellable {
                    cancel_queued_preparation(
                        &sess,
                        deferred.submission.id,
                        cancellable,
                        abort_reason.clone(),
                    )
                    .await;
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
        if dispatch_submission(Arc::clone(&sess), Arc::clone(&config), queued, Some(&mut exec_approval_tail)).await {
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
        cancel_queued_preparation(&sess, id, cancellable, TurnAbortReason::SessionShutdown).await;
    }
    for queued in ordered {
        let cancellable = matches!(
            queued.submission.op,
            Op::UserInput { .. } | Op::Review { .. } | Op::Compact
        );
        cancel_queued_preparation(
            &sess,
            queued.submission.id,
            cancellable,
            TurnAbortReason::SessionShutdown,
        )
        .await;
    }
    // If the submission loop exits because the channel closed without an
    // explicit shutdown op, still run session teardown.
    if !shutdown_received {
        let mut runtime = shutdown_session_runtime(&sess).await;
        if let Some(error) = runtime.error.take() {
            warn!(
                "completed-tool history was not durable when the submission channel closed: {error}"
            );
        }
        sess.emit_thread_stop_lifecycle().await;
        if let Err(err) = shutdown_thread_persistence(&sess, runtime).await {
            warn!("failed to shutdown thread persistence after submission channel closed: {err}");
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
    debug!("Agent loop exited");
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

async fn dispatch_submission(
    sess: Arc<Session>,
    config: Arc<Config>,
    queued: super::QueuedSubmission,
    exec_approval_tail: Option<&mut ExecApprovalTail>,
) -> bool {
    let super::QueuedSubmission {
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
    debug!(
        submission.id = sub.id.as_str(),
        codex.op = sub.op.kind(),
        client_user_message_id = ?sub.client_user_message_id,
        "Submission"
    );
    let dispatch_span = submission_dispatch_span(&sub);
    async {
        if matches!(&sub.op, Op::UserInput { .. } | Op::Review { .. }) {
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
                    tracing::warn!(%error, "background process cleanup remains unconfirmed");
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
            Op::RefreshMcpServers { config } => {
                refresh_mcp_servers(&sess, config).await;
                false
            }
            Op::ReloadUserConfig => {
                reload_user_config(&sess).await;
                false
            }
            Op::Compact => {
                let Some(admission) = manual_compact else {
                    unreachable!("compact submissions carry an admission");
                };
                compact(&sess, sub.id.clone(), &admission).await;
                false
            }
            Op::ThreadRollback { num_turns } => {
                thread_rollback(&sess, sub.id.clone(), num_turns).await;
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
            Op::Review { review_request } => {
                review(&sess, &config, sub.id.clone(), review_request).await;
                false
            }

            _ => false, // Ignore unknown ops; enum is non_exhaustive to allow extensions.
        }
    }
    .instrument(dispatch_span)
    .await
}

pub(super) fn submission_dispatch_span(sub: &Submission) -> tracing::Span {
    let op_name = sub.op.kind();
    let span_name = format!("op.dispatch.{op_name}");
    let dispatch_span = info_span!(
        "submission_dispatch",
        otel.name = span_name.as_str(),
        submission.id = sub.id.as_str(),
        codex.op = op_name
    );
    if let Some(trace) = sub.trace.as_ref()
        && !set_parent_from_w3c_trace_context(&dispatch_span, trace)
    {
        warn!(
            submission.id = sub.id.as_str(),
            "ignoring invalid submission trace carrier"
        );
    }
    dispatch_span
}

