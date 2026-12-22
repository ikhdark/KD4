use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::FileChangeRequestApprovalResponse;
use codex_app_server_protocol_types::GrantedPermissionProfile as V2GrantedPermissionProfile;
use codex_app_server_protocol_types::McpServerElicitationAction;
use codex_app_server_protocol_types::McpServerElicitationRequestParams;
use codex_app_server_protocol_types::McpServerElicitationRequestResponse;
use codex_app_server_protocol_types::PermissionsRequestApprovalResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_app_server_protocol_types::ToolRequestUserInputResponse;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse as CoreRequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputAnswer as CoreRequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputResponse as CoreRequestUserInputResponse;
use codex_sandboxing::policy_transforms::intersect_uri_permission_profiles;
use codex_utils_path_uri::PathUri;
use crate::outgoing_message::ClientRequestResult;
use crate::outgoing_message::PendingClientRequest;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::outgoing_message::client_request_unavailable;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_state::resolve_server_request_on_thread_listener;
use crate::thread_status::ThreadWatchActiveGuard;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::error;

pub(super) fn recommended_user_input_response(
    questions: &[RequestUserInputQuestion],
) -> Option<CoreRequestUserInputResponse> {
    if questions.is_empty() {
        return None;
    }
    let answers = questions
        .iter()
        .map(|question| {
            if question.is_secret {
                return None;
            }
            let mut recommended = question
                .options
                .as_ref()?
                .iter()
                .filter(|option| option.label.trim_end().ends_with("(Recommended)"));
            let label = &recommended.next()?.label;
            if recommended.next().is_some() {
                return None;
            }
            Some((
                question.id.clone(),
                CoreRequestUserInputAnswer {
                    answers: vec![label.clone()],
                    selected_option_index: None,
                },
            ))
        })
        .collect::<Option<HashMap<_, _>>>()?;
    Some(CoreRequestUserInputResponse {
        answers,
        interrupted: false,
        disposition: Some(RequestUserInputDisposition::TimedOut),
    })
}

pub(super) async fn on_request_user_input_response(
    event_turn_id: String,
    call_id: String,
    pending_request_id: Option<RequestId>,
    response: Option<CoreRequestUserInputResponse>,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    user_input_guard: ThreadWatchActiveGuard,
) {
    if let Some(pending_request_id) = pending_request_id
        && let Err(error) =
            resolve_server_request_on_thread_listener(&thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(user_input_guard);
    let Some(response) = response else {
        return;
    };

    if let Err(err) = conversation
        .submit(Op::UserInputAnswer {
            id: event_turn_id,
            call_id: Some(call_id),
            response,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit UserInputAnswer: {err}");
    }
}

fn interrupted_request_user_input_response() -> CoreRequestUserInputResponse {
    CoreRequestUserInputResponse {
        disposition: Some(
            codex_protocol::request_user_input::RequestUserInputDisposition::TransportError,
        ),
        answers: HashMap::new(),
        interrupted: true,
    }
}

pub(super) fn request_user_input_response_from_client_result(
    response: std::result::Result<ClientRequestResult, oneshot::error::RecvError>,
) -> Option<CoreRequestUserInputResponse> {
    match response {
        Ok(Ok(value)) => {
            let response = match serde_json::from_value::<ToolRequestUserInputResponse>(value) {
                Ok(response) => response,
                Err(err) => {
                    error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to deserialize ToolRequestUserInputResponse: {err}");
                    return Some(interrupted_request_user_input_response());
                }
            };
            Some(CoreRequestUserInputResponse {
                disposition: response.disposition,
                interrupted: response.interrupted,
                answers: response
                    .answers
                    .into_iter()
                    .map(|(id, answer)| {
                        (
                            id,
                            CoreRequestUserInputAnswer {
                                answers: answer.answers,
                                selected_option_index: answer.selected_option_index,
                            },
                        )
                    })
                    .collect(),
            })
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => None,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed with client error: {err:?}");
            Some(interrupted_request_user_input_response())
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            Some(interrupted_request_user_input_response())
        }
    }
}

/// Service initialization forms through the same typed client request/response
/// mapping before a thread/listener exists. Dropping the operation retires its
/// outgoing callback; no provisional thread is exposed to turn/start.
pub(crate) async fn with_startup_mcp_elicitation<F: std::future::Future>(
    outgoing: Arc<crate::outgoing_message::OutgoingMessageSender>,
    connection_id: crate::outgoing_message::ConnectionId,
    future: F,
) -> F::Output {
    codex_mcp::StartupElicitationHandler::new(move |thread_id, request| {
        let outgoing = Arc::clone(&outgoing);
        async move {
            let cancel = || codex_rmcp_client::ElicitationResponse {
                action: codex_rmcp_client::ElicitationAction::Cancel,
                content: None,
                meta: None,
            };
            let response_mode = McpElicitationResponseMode::from(&request.request);
            let Ok(request_body) = request.request.try_into() else {
                return cancel();
            };
            let result = outgoing
                .send_request_to_connections_and_wait(
                    Some(&[connection_id]),
                    ServerRequestPayload::McpServerElicitationRequest(
                        McpServerElicitationRequestParams {
                            thread_id: thread_id.to_string(),
                            turn_id: None,
                            server_name: request.server_name,
                            request: request_body,
                        },
                    ),
                    Some(thread_id),
                )
                .await;
            let response = mcp_server_elicitation_response_from_client_result(result, response_mode)
                .unwrap_or(McpServerElicitationRequestResponse {
                    action: McpServerElicitationAction::Decline,
                    content: None,
                    meta: None,
                });
            let action = match response.action {
                McpServerElicitationAction::Accept => codex_rmcp_client::ElicitationAction::Accept,
                McpServerElicitationAction::Decline => {
                    codex_rmcp_client::ElicitationAction::Decline
                }
                McpServerElicitationAction::Cancel => codex_rmcp_client::ElicitationAction::Cancel,
            };
            let content = match action {
                codex_rmcp_client::ElicitationAction::Accept
                    if matches!(response_mode, McpElicitationResponseMode::OpenAiForm) =>
                {
                    Some(response.content.unwrap_or_else(|| serde_json::json!({})))
                }
                codex_rmcp_client::ElicitationAction::Accept => response.content,
                _ => None,
            };
            codex_rmcp_client::ElicitationResponse {
                action,
                content,
                meta: response.meta,
            }
        }
    })
    .scope(future)
    .await
}

pub(super) async fn on_mcp_server_elicitation_response(
    server_name: String,
    request_id: codex_protocol::mcp::RequestId,
    pending_request_id: Option<RequestId>,
    reply: Result<McpServerElicitationRequestResponse, ElicitationReplyFailure>,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    permission_guard: ThreadWatchActiveGuard,
) {
    if let Some(pending_request_id) = pending_request_id
        && let Err(error) =
            resolve_server_request_on_thread_listener(&thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(permission_guard);

    let (response, failure) = match reply {
        Ok(response) => (response, None),
        Err(failure) => (
            McpServerElicitationRequestResponse {
                action: McpServerElicitationAction::Decline,
                content: None,
                meta: None,
            },
            Some(failure),
        ),
    };
    if let Err(err) = conversation
        .submit(Op::ResolveElicitation {
            server_name,
            request_id,
            decision: response.action.to_core(),
            content: response.content,
            meta: response.meta,
            failure,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit ResolveElicitation: {err}");
    }
}

#[derive(Clone, Copy)]
pub(super) enum McpElicitationResponseMode {
    ToolApproval,
    Form,
    Url,
    OpenAiForm,
}

impl From<&codex_protocol::approvals::ElicitationRequest> for McpElicitationResponseMode {
    fn from(request: &codex_protocol::approvals::ElicitationRequest) -> Self {
        use codex_protocol::approvals::ElicitationRequest;

        use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY;
        use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL;

        match request {
            ElicitationRequest::Form { meta: Some(meta), .. }
                if meta.get(APPROVAL_KIND_KEY).and_then(serde_json::Value::as_str)
                    == Some(APPROVAL_KIND_MCP_TOOL_CALL) =>
            {
                Self::ToolApproval
            }
            ElicitationRequest::Form { .. } => Self::Form,
            ElicitationRequest::Url { .. } => Self::Url,
            ElicitationRequest::OpenAiForm { .. } => Self::OpenAiForm,
        }
    }
}

impl McpElicitationResponseMode {
    fn validate_response(
        self,
        response: &McpServerElicitationRequestResponse,
    ) -> Result<(), &'static str> {
        if matches!(self, Self::OpenAiForm) {
            return Ok(());
        }
        if response.meta.as_ref().is_some_and(|meta| !meta.is_object()) {
            return Err("MCP elicitation _meta must be an object");
        }
        if matches!(self, Self::ToolApproval)
            && response.action == McpServerElicitationAction::Accept
            && !response
                .content
                .as_ref()
                .and_then(serde_json::Value::as_object)
                .is_some_and(serde_json::Map::is_empty)
        {
            return Err("MCP tool approval acceptance requires an empty form object");
        }
        if let Some(content) = &response.content {
            if matches!(self, Self::Url) {
                return Err("MCP URL elicitation responses cannot contain form content");
            }
            if !content.is_object() {
                return Err("MCP elicitation form content must be an object");
            }
        }
        Ok(())
    }
}

pub(super) fn mcp_server_elicitation_response_from_client_result(
    response: std::result::Result<ClientRequestResult, oneshot::error::RecvError>,
    mode: McpElicitationResponseMode,
) -> Result<McpServerElicitationRequestResponse, ElicitationReplyFailure> {
    let reply = match response {
        Ok(Ok(value)) => serde_json::from_value::<McpServerElicitationRequestResponse>(value)
            .map_err(|_| "invalid response envelope")
            .and_then(|response| mode.validate_response(&response).map(|()| response))
            .map_err(|reason| {
                error!(target: "codex_app_server_handlers::bespoke_event_handling", reason, "invalid MCP server elicitation response from client");
                ElicitationReplyFailure::InvalidResponse
            }),
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => {
            Ok(McpServerElicitationRequestResponse {
                action: McpServerElicitationAction::Cancel,
                content: None,
                meta: None,
            })
        }
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "MCP elicitation request failed: {err:?}");
            Err(if client_request_unavailable(&err) {
                ElicitationReplyFailure::ClientUnavailable
            } else {
                ElicitationReplyFailure::InvalidResponse
            })
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "MCP elicitation response channel closed: {err:?}");
            Err(ElicitationReplyFailure::MissingResponse)
        }
    };
    if matches!(mode, McpElicitationResponseMode::ToolApproval) {
        reply
    } else {
        // Server-initiated forms and install suggestions still receive the
        // normal MCP denial response for a failed client interaction.
        Ok(reply.unwrap_or(McpServerElicitationRequestResponse {
            action: McpServerElicitationAction::Decline,
            content: None,
            meta: None,
        }))
    }
}

pub(super) async fn on_request_permissions_response(
    pending_response: PendingRequestPermissionsResponse,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
) {
    let PendingRequestPermissionsResponse {
        call_id,
        requested_permissions,
        request_cwd,
        pending_request_id,
        outgoing,
        receiver,
        request_permissions_guard,
    } = pending_response;
    let response = receiver.await;
    if let Some(pending_request_id) = pending_request_id.clone()
        && let Err(error) =
            resolve_server_request_on_thread_listener(&thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(request_permissions_guard);
    let Some(response) = request_permissions_response_from_client_result(
        requested_permissions,
        response,
        &request_cwd,
    ) else {
        return;
    };
    if let Some(pending_request_id) = pending_request_id {
        outgoing
            .track_effective_permissions_approval_response(pending_request_id, response.clone());
    }

    if let Err(err) = conversation
        .submit(Op::RequestPermissionsResponse {
            id: call_id,
            response,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit RequestPermissionsResponse: {err}");
    }
}

pub(super) struct PendingRequestPermissionsResponse {
    pub(super) call_id: String,
    pub(super) requested_permissions: CoreRequestPermissionProfile,
    pub(super) request_cwd: PathUri,
    pub(super) pending_request_id: Option<RequestId>,
    pub(super) outgoing: ThreadScopedOutgoingMessageSender,
    pub(super) receiver: PendingClientRequest,
    pub(super) request_permissions_guard: ThreadWatchActiveGuard,
}

fn request_permissions_response_from_client_result(
    requested_permissions: CoreRequestPermissionProfile,
    response: std::result::Result<ClientRequestResult, oneshot::error::RecvError>,
    cwd: &PathUri,
) -> Option<CoreRequestPermissionsResponse> {
    let mut value = match response {
        Ok(Ok(value)) => value,
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => return None,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed with client error: {err:?}");
            return Some(CoreRequestPermissionsResponse {
                permissions: Default::default(),
                scope: CorePermissionGrantScope::Turn,
            });
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            return Some(CoreRequestPermissionsResponse {
                permissions: Default::default(),
                scope: CorePermissionGrantScope::Turn,
            });
        }
    };

    // The desktop includes this flag even for ordinary user review. Only
    // explicit false is equivalent to omission; unsupported grants still fail closed.
    if let Some(fields) = value.as_object_mut()
        && fields.get("strictAutoReview") == Some(&serde_json::Value::Bool(false))
    {
        fields.remove("strictAutoReview");
    }
    let response = serde_json::from_value::<PermissionsRequestApprovalResponse>(value)
        .unwrap_or_else(|err| {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to deserialize PermissionsRequestApprovalResponse: {err}");
            PermissionsRequestApprovalResponse {
                permissions: V2GrantedPermissionProfile::default(),
                scope: codex_app_server_protocol_types::PermissionGrantScope::Turn,
            }
        });
    let granted_permissions = match response.permissions.into_core_with_cwd(cwd) {
        Ok(permissions) => permissions,
        Err(error) => {
            tracing::warn!(target: "codex_app_server_handlers::bespoke_event_handling", %error, "invalid granted filesystem paths; rejecting the entire permission grant");
            return Some(CoreRequestPermissionsResponse {
                permissions: Default::default(),
                scope: CorePermissionGrantScope::Turn,
            });
        }
    };
    let permissions = if granted_permissions.is_empty() {
        CoreRequestPermissionProfile::default()
    } else {
        intersect_uri_permission_profiles(requested_permissions.into(), granted_permissions, cwd)
            .into()
    };
    Some(CoreRequestPermissionsResponse {
        permissions,
        scope: response.scope.to_core(),
    })
}

fn map_file_change_approval_decision(decision: FileChangeApprovalDecision) -> ReviewDecision {
    match decision {
        FileChangeApprovalDecision::Accept => ReviewDecision::Approved,
        FileChangeApprovalDecision::AcceptForSession => ReviewDecision::ApprovedForSession,
        FileChangeApprovalDecision::Decline => ReviewDecision::Denied,
        FileChangeApprovalDecision::Cancel => ReviewDecision::Abort,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn on_file_change_request_approval_response(
    item_id: String,
    pending_request_id: Option<RequestId>,
    receiver: PendingClientRequest,
    codex: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    permission_guard: ThreadWatchActiveGuard,
) {
    let response = receiver.await;
    if let Some(pending_request_id) = pending_request_id
        && let Err(error) =
            resolve_server_request_on_thread_listener(&thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(permission_guard);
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
pub(super) async fn on_command_execution_request_approval_response(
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
    if let Some(pending_request_id) = pending_request_id
        && let Err(error) =
            resolve_server_request_on_thread_listener(&thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(permission_guard);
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
