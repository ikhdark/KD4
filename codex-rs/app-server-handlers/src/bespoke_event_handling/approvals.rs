//! Owns the client approval of commands or file changes.

use std::sync::Arc;

use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::FileChangeRequestApprovalResponse;
use codex_app_server_protocol_types::RequestId;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use tokio::sync::Mutex;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::PendingClientRequest;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchActiveGuard;

fn map_file_change_approval_decision(decision: FileChangeApprovalDecision) -> ReviewDecision {
    match decision {
        FileChangeApprovalDecision::Accept => ReviewDecision::Approved,
        FileChangeApprovalDecision::AcceptForSession => ReviewDecision::ApprovedForSession,
        FileChangeApprovalDecision::Decline => ReviewDecision::Denied,
        FileChangeApprovalDecision::Cancel => ReviewDecision::Abort,
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::bespoke_event_handling) async fn on_file_change_request_approval_response(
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
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed with client error: {err:?}");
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
pub(in crate::bespoke_event_handling) async fn on_command_execution_request_approval_response(
    event_turn_id: String,
    conversation_id: ThreadId,
    approval_id: Option<String>,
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
                CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment { network_policy_amendment } =>
                    ReviewDecision::NetworkPolicyAmendment {
                        network_policy_amendment: network_policy_amendment.into_core(),
                    },
                CommandExecutionApprovalDecision::Decline => ReviewDecision::Denied,
                CommandExecutionApprovalDecision::Cancel => ReviewDecision::Abort,
            }
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => return,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed with client error: {err:?}");
            ReviewDecision::Denied
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            ReviewDecision::Denied
        }
    };

    if let Err(err) = conversation
        .submit(Op::ExecApproval {
            id: approval_id.unwrap_or_else(|| item_id.clone()),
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
