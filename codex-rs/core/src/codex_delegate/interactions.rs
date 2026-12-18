use std::collections::HashMap;
use std::sync::Arc;
use codex_async_utils::OrCancelExt;
use codex_protocol::approvals::ElicitationAction as ProtocolElicitationAction;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RequestUserInputEvent;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionsArgs;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_utils_path_uri::PathUri;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use crate::session::Codex;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) fn is_delegate_interaction(msg: &EventMsg) -> bool {
    matches!(
        msg,
        EventMsg::ExecApprovalRequest(_)
            | EventMsg::ApplyPatchApprovalRequest(_)
            | EventMsg::RequestPermissions(_)
            | EventMsg::RequestUserInput(_)
            | EventMsg::ElicitationRequest(_)
    )
}

pub(super) async fn forward_interaction(
    codex: Arc<Codex>,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    event: Event,
) {
    match event.msg {
        EventMsg::ExecApprovalRequest(request) => {
            handle_exec_approval(&codex, event.id, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::ApplyPatchApprovalRequest(request) => {
            handle_patch_approval(&codex, &parent_session, &parent_ctx, request, &cancel_token).await;
        }
        EventMsg::RequestPermissions(request) => {
            handle_request_permissions(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::RequestUserInput(request) => {
            handle_request_user_input(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::ElicitationRequest(request) => {
            handle_elicitation_request(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        _ => unreachable!("the delegate admits only interaction events here"),
    }
}

// Child call IDs are local to their origin; pending requests on the shared
// parent must never overwrite each other or consume a child's response ID.
fn delegate_parent_interaction_id() -> String {
    format!("delegate-{}", uuid::Uuid::new_v4())
}

/// Handle an ExecApprovalRequest by consulting the parent session and replying.
async fn handle_exec_approval(
    codex: &Codex,
    turn_id: String,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ExecApprovalRequestEvent,
    cancel_token: &CancellationToken,
) {
    let approval_id_for_op = event.effective_approval_id();
    let parent_approval_id = delegate_parent_interaction_id();
    let ExecApprovalRequestEvent {
        call_id,
        environment_id,
        command,
        cwd,
        cwd_uri,
        reason,
        network_approval_context,
        proposed_execpolicy_amendment,
        additional_permissions,
        available_decisions,
        ..
    } = event;
    let decision = await_approval_with_cancel(
        parent_session.request_command_approval(
            parent_ctx,
            call_id,
            Some(parent_approval_id.clone()),
            environment_id,
            command,
            cwd_uri.unwrap_or_else(|| PathUri::from_abs_path(&cwd)),
            reason,
            network_approval_context,
            proposed_execpolicy_amendment,
            additional_permissions,
            available_decisions,
        ),
        parent_session,
        &parent_approval_id,
        cancel_token,
    )
    .await;

    let _ = codex
        .submit(Op::ExecApproval {
            id: approval_id_for_op,
            turn_id: Some(turn_id),
            decision,
        })
        .or_cancel(cancel_token)
        .await;
}

/// Handle an ApplyPatchApprovalRequest by consulting the parent session and replying.
async fn handle_patch_approval(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ApplyPatchApprovalRequestEvent,
    cancel_token: &CancellationToken,
) {
    let ApplyPatchApprovalRequestEvent {
        call_id,
        changes,
        reason,
        grant_root,
        ..
    } = event;
    let parent_approval_id = delegate_parent_interaction_id();
    let decision = {
        let decision = parent_session.request_patch_approval(
            parent_ctx, parent_approval_id.clone(), changes, reason, grant_root,
        );
        await_approval_with_cancel(decision, parent_session, &parent_approval_id, cancel_token).await
    };
    let _ = codex
        .submit(Op::PatchApproval {
            id: call_id,
            decision,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn handle_request_user_input(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: RequestUserInputEvent,
    cancel_token: &CancellationToken,
) {
    let call_id = event.call_id;
    let id = event.turn_id;
    let parent_call_id = delegate_parent_interaction_id();
    let mut args = RequestUserInputArgs {
        questions: event.questions,
        auto_resolution_ms: None,
    };
    // A question emitted by a delegated runtime cannot authorize the parent
    // plan. Preserve ordinary forwarding and translate its wire IDs back only
    // for the child; the accepted parent input uses the non-authority IDs.
    let mut forwarded_scope_ids = Vec::new();
    for question in &mut args.questions {
        if question.id.starts_with(crate::plan_store::SCOPE_REDUCTION_QUESTION_PREFIX) {
            let delegated_id = format!("delegated_{}_{}", parent_call_id, question.id);
            let original = std::mem::replace(&mut question.id, delegated_id.clone());
            forwarded_scope_ids.push((delegated_id, original));
        }
    }
    let response_fut = async {
        parent_session
            .request_user_input_with_outcome(
                parent_ctx,
                parent_call_id.clone(),
                args,
                event.auto_resolution_ms,
            )
            .await
            .ok()
            .flatten()
    };
    let mut response = await_user_input_with_cancel(
        response_fut,
        parent_session,
        &parent_ctx.sub_id,
        &parent_call_id,
        cancel_token,
    )
    .await;
    for (forwarded, original) in forwarded_scope_ids {
        if let Some(answer) = response.answers.remove(&forwarded) {
            response.answers.insert(original, answer);
        }
    }
    let answer = codex.submit(Op::UserInputAnswer {
        id,
        call_id: Some(call_id),
        response,
    });
    tokio::pin!(answer);
    let accepted = tokio::select! {
        biased;
        result = &mut answer => result.is_ok(),
        () = cancel_token.cancelled() => {
            // Continue the same admission future; a new submission could
            // duplicate an answer already delivered to the child.
            matches!(timeout(Duration::from_millis(500), &mut answer).await, Ok(Ok(_)))
        }
    };
    if !accepted {
        cancel_token.cancel();
    }
}

fn protocol_elicitation_id(id: &codex_protocol::mcp::RequestId) -> rmcp::model::RequestId {
    match id {
        codex_protocol::mcp::RequestId::String(value) => {
            rmcp::model::NumberOrString::String(Arc::from(value.as_str()))
        }
        codex_protocol::mcp::RequestId::Integer(value) => {
            rmcp::model::NumberOrString::Number(*value)
        }
    }
}

async fn handle_elicitation_request(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ElicitationRequestEvent,
    cancel_token: &CancellationToken,
) {
    let rmcp_id = protocol_elicitation_id(&event.id);
    let request = parent_session.request_mcp_server_elicitation(
        parent_ctx,
        event.server_name.clone(),
        rmcp_id,
        event.request.clone(),
    );
    let (response, failure) = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => (None, None),
        outcome = request => (outcome.response, outcome.failure),
    };
    let (decision, content, meta) = response.map_or(
        (ProtocolElicitationAction::Cancel, None, None),
        |response| {
            let decision = match response.action {
                codex_rmcp_client::ElicitationAction::Accept => ProtocolElicitationAction::Accept,
                codex_rmcp_client::ElicitationAction::Decline => ProtocolElicitationAction::Decline,
                codex_rmcp_client::ElicitationAction::Cancel => ProtocolElicitationAction::Cancel,
                // An action Codex cannot represent is not a user acceptance.
                _ => ProtocolElicitationAction::Cancel,
            };
            (decision, response.content, response.meta)
        },
    );
    let _ = codex
        .submit(Op::ResolveElicitation {
            server_name: event.server_name,
            request_id: event.id,
            decision,
            content,
            meta,
            failure,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn handle_request_permissions(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: RequestPermissionsEvent,
    cancel_token: &CancellationToken,
) {
    let call_id = event.call_id;
    let parent_call_id = delegate_parent_interaction_id();
    let args = RequestPermissionsArgs {
        reason: event.reason,
        permissions: event.permissions,
    };
    let cwd = event.cwd.unwrap_or_else(|| parent_ctx.cwd().clone());
    let response_fut = parent_session.request_permissions_for_cwd(
        parent_ctx,
        parent_call_id.clone(),
        args,
        cwd,
        cancel_token.clone(),
    );
    let response =
        await_request_permissions_with_cancel(response_fut, parent_session, &parent_call_id, cancel_token)
            .await;
    let _ = codex
        .submit(Op::RequestPermissionsResponse {
            id: call_id,
            response,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn await_user_input_with_cancel<F>(
    fut: F,
    parent_session: &Arc<Session>,
    sub_id: &str,
    call_id: &str,
    cancel_token: &CancellationToken,
) -> RequestUserInputResponse
where
    F: core::future::Future<Output = Option<RequestUserInputResponse>>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            let empty = RequestUserInputResponse {
                disposition: Some(codex_protocol::request_user_input::RequestUserInputDisposition::Interrupted),
                answers: HashMap::new(),
                interrupted: true,
            };
            parent_session
                .notify_user_input_response_for_request(sub_id, Some(call_id), empty.clone())
                .await;
            empty
        }
        response = fut => response.unwrap_or_else(|| RequestUserInputResponse {
            disposition: Some(codex_protocol::request_user_input::RequestUserInputDisposition::Interrupted),
            answers: HashMap::new(),
            interrupted: true,
        }),
    }
}

async fn await_request_permissions_with_cancel<F>(
    fut: F,
    parent_session: &Session,
    call_id: &str,
    cancel_token: &CancellationToken,
) -> RequestPermissionsResponse
where
    F: core::future::Future<Output = Option<RequestPermissionsResponse>>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            let empty = RequestPermissionsResponse {
                permissions: Default::default(),
                scope: PermissionGrantScope::Turn,
            };
            parent_session
                .notify_request_permissions_response(call_id, empty.clone())
                .await;
            empty
        }
        response = fut => response.unwrap_or_else(|| RequestPermissionsResponse {
            permissions: Default::default(),
            scope: PermissionGrantScope::Turn,
        }),
    }
}

/// Await an approval decision, aborting on cancellation.
async fn await_approval_with_cancel<F>(
    fut: F,
    parent_session: &Session,
    approval_id: &str,
    cancel_token: &CancellationToken,
) -> codex_protocol::protocol::ReviewDecision
where
    F: core::future::Future<Output = codex_protocol::protocol::ReviewDecision>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            parent_session
                .notify_approval(approval_id, codex_protocol::protocol::ReviewDecision::Abort)
                .await;
            codex_protocol::protocol::ReviewDecision::Abort
        }
        decision = fut => {
            decision
        }
    }
}
