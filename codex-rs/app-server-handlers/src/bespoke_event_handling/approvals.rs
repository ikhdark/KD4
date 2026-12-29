//! Owns the client approval of commands or file changes.

use std::sync::Arc;

use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalParams;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol_types::ExecPolicyAmendment as V2ExecPolicyAmendment;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::FileChangeRequestApprovalParams;
use codex_app_server_protocol_types::FileChangeRequestApprovalResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use tokio::sync::Mutex;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::PendingClientRequest;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchActiveGuard;
use crate::thread_status::ThreadWatchManager;
use codex_utils_path_uri::PathUri;
use super::client_error_response;

fn map_file_change_approval_decision(decision: FileChangeApprovalDecision) -> ReviewDecision {
    match decision {
        FileChangeApprovalDecision::Accept => ReviewDecision::Approved,
        FileChangeApprovalDecision::AcceptForSession => ReviewDecision::ApprovedForSession,
        FileChangeApprovalDecision::Decline => ReviewDecision::Denied,
        FileChangeApprovalDecision::Cancel => ReviewDecision::Abort,
    }
}

#[allow(clippy::too_many_arguments)]
async fn on_file_change_request_approval_response(
    item_id: String,
    pending_request_id: Option<RequestId>,
    receiver: PendingClientRequest,
    codex: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    permission_guard: ThreadWatchActiveGuard,
) {
    let response = receiver.await;
    finish_client_request(&thread_state, pending_request_id, permission_guard).await;
    let decision = match response {
        Ok(Ok(value)) => {
            let response = serde_json::from_value::<FileChangeRequestApprovalResponse>(value)
                .unwrap_or_else(|err| {
                    error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to deserialize FileChangeRequestApprovalResponse: {err}");
                    FileChangeRequestApprovalResponse {
                        decision: FileChangeApprovalDecision::Decline,
                    }
                });

            map_file_change_approval_decision(response.decision)
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => return,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", client_error_response(&err));
            ReviewDecision::Denied
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            ReviewDecision::Denied
        }
    };

    if let Err(err) = codex
        .submit(Op::PatchApproval {
            id: item_id,
            decision,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit PatchApproval: {err}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn on_command_execution_request_approval_response(
    event_turn_id: String,
    conversation_id: ThreadId,
    item_id: String,
    pending_request_id: Option<RequestId>,
    receiver: PendingClientRequest,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    permission_guard: ThreadWatchActiveGuard,
) {
    let response = receiver.await;
    let observation = codex_protocol::timing::observations::Span::start(
        "approval_command_resume",
        &conversation_id.to_string(),
        &event_turn_id,
        &item_id,
        serde_json::json!({
            "request_id": pending_request_id,
            "scope": "client_response_to_core_approval_submission_not_process_start",
            "boundary_version": 2,
            "policy_deadline": "none_waits_for_user_or_turn_transition",
            "response_received": matches!(&response, Ok(Ok(_))),
        }),
    );
    finish_client_request(&thread_state, pending_request_id, permission_guard).await;
    let decision = match response {
        Ok(Ok(value)) => {
            let response = serde_json::from_value::<CommandExecutionRequestApprovalResponse>(value)
                .unwrap_or_else(|err| {
                    error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to deserialize CommandExecutionRequestApprovalResponse: {err}");
                    CommandExecutionRequestApprovalResponse {
                        decision: CommandExecutionApprovalDecision::Decline,
                    }
                });
            match response.decision {
                CommandExecutionApprovalDecision::Accept => ReviewDecision::Approved,
                CommandExecutionApprovalDecision::AcceptForSession => ReviewDecision::ApprovedForSession,
                CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment { execpolicy_amendment } =>
                    ReviewDecision::ApprovedExecpolicyAmendment {
                        proposed_execpolicy_amendment: execpolicy_amendment.into_core(),
                    },
                CommandExecutionApprovalDecision::Decline => ReviewDecision::Denied,
                CommandExecutionApprovalDecision::Cancel => ReviewDecision::Abort,
            }
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => return,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", client_error_response(&err));
            ReviewDecision::Denied
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            ReviewDecision::Denied
        }
    };

    if let Err(err) = conversation
        .submit(Op::ExecApproval {
            id: item_id,
            turn_id: Some(event_turn_id),
            decision,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit ExecApproval: {err}");
        observation.finish("core_submission_failed", serde_json::Value::Null);
    } else {
        observation.finish("core_submission_accepted", serde_json::Value::Null);
    }
}

pub(in crate::bespoke_event_handling) async fn request_file_change_approval(
    event: ApplyPatchApprovalRequestEvent,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let permission_guard = thread_watch_manager
        .note_permission_requested(&conversation_id.to_string())
        .await;
    let item_id = event.call_id.clone();

    let params = FileChangeRequestApprovalParams {
        thread_id: conversation_id.to_string(),
        turn_id: event.turn_id.clone(),
        item_id: item_id.clone(),
        started_at_ms: event.started_at_ms,
        reason: event.reason.clone(),
    };
    let (pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::FileChangeRequestApproval(params))
        .await;
    tokio::spawn(async move {
        on_file_change_request_approval_response(
            item_id,
            pending_request_id,
            rx,
            conversation,
            thread_state.clone(),
            permission_guard,
        )
        .await;
    });
}

pub(in crate::bespoke_event_handling) async fn request_command_approval(
    ev: ExecApprovalRequestEvent,
    event_turn_id: String,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_state: Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let permission_guard = thread_watch_manager
        .note_permission_requested(&conversation_id.to_string())
        .await;
    let ExecApprovalRequestEvent {
        call_id,
        turn_id,
        started_at_ms,
        command,
        cwd,
        reason,
        proposed_execpolicy_amendment,
        available_decisions,
        parsed_cmd,
    } = ev;
    // Approval can be shown from its own request fields. A declined
    // request never starts an execution item; the command owner alone
    // publishes the execution lifecycle if a process is admitted.
    let cwd = PathUri::from_abs_path(&cwd);
    let params = CommandExecutionRequestApprovalParams {
        thread_id: conversation_id.to_string(),
        turn_id: turn_id.clone(),
        item_id: call_id.clone(),
        started_at_ms,
        reason,
        command: codex_app_server_protocol_types::command_display_string_for_path_uri(&command, &cwd),
        command_actions: codex_app_server_protocol_types::command_actions_for_path_uri(&parsed_cmd, &cwd),
        cwd: cwd.into(),
        proposed_execpolicy_amendment: proposed_execpolicy_amendment.map(V2ExecPolicyAmendment::from),
        available_decisions: available_decisions
            .into_iter()
            .map(CommandExecutionApprovalDecision::from)
            .collect(),
    };
    let (pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::CommandExecutionRequestApproval(
            params,
        ))
        .await;
    tokio::spawn(async move {
        on_command_execution_request_approval_response(
            event_turn_id,
            conversation_id,
            call_id,
            pending_request_id,
            rx,
            conversation,
            thread_state.clone(),
            permission_guard,
        )
        .await;
    });
}
