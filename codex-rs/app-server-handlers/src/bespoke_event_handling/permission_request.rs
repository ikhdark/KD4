//! Owns an agent's request for more permissions.

use std::sync::Arc;

use codex_app_server_protocol_types::GrantedPermissionProfile as V2GrantedPermissionProfile;
use codex_app_server_protocol_types::PermissionsRequestApprovalParams;
use codex_app_server_protocol_types::PermissionsRequestApprovalResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Op;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse as CoreRequestPermissionsResponse;
use codex_sandboxing::policy_transforms::intersect_uri_permission_profiles;
use codex_utils_path_uri::PathUri;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::ClientRequestResult;
use crate::outgoing_message::PendingClientRequest;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchActiveGuard;
use crate::thread_status::ThreadWatchManager;
use super::client_error_response;

async fn on_request_permissions_response(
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
    finish_client_request(
        &thread_state,
        pending_request_id.clone(),
        request_permissions_guard,
    )
    .await;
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

struct PendingRequestPermissionsResponse {
    call_id: String,
    requested_permissions: CoreRequestPermissionProfile,
    request_cwd: PathUri,
    pending_request_id: Option<RequestId>,
    outgoing: ThreadScopedOutgoingMessageSender,
    receiver: PendingClientRequest,
    request_permissions_guard: ThreadWatchActiveGuard,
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
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", client_error_response(&err));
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

pub(in crate::bespoke_event_handling) async fn request_permissions(
    request: RequestPermissionsEvent,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_state: Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let permission_guard = thread_watch_manager
        .note_permission_requested(&conversation_id.to_string())
        .await;
    let requested_permissions = request.permissions.clone();
    let request_cwd = match request.cwd.clone() {
        Some(cwd) => cwd,
        None => conversation.config_snapshot().await.cwd().clone(),
    };
    let request_cwd_uri = PathUri::from_abs_path(&request_cwd);
    let params = PermissionsRequestApprovalParams {
        thread_id: conversation_id.to_string(),
        turn_id: request.turn_id.clone(),
        item_id: request.call_id.clone(),
        started_at_ms: request.started_at_ms,
        cwd: request_cwd,
        cwd_uri: request_cwd_uri.clone(),
        reason: request.reason,
        permissions: request.permissions.into(),
    };
    let (pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::PermissionsRequestApproval(params))
        .await;
    let pending_response = PendingRequestPermissionsResponse {
        call_id: request.call_id,
        requested_permissions,
        request_cwd: request_cwd_uri,
        pending_request_id,
        outgoing,
        receiver: rx,
        request_permissions_guard: permission_guard,
    };
    tokio::spawn(async move {
        on_request_permissions_response(pending_response, conversation, thread_state).await;
    });
}
