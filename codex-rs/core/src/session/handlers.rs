//! Forwarding simple operations to the session method that owns them.

use codex_protocol::error::CodexErr;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use crate::tasks::UserShellCommandMode;
use crate::tasks::UserShellCommandTask;
use crate::tasks::execute_user_shell_command;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputResponse;

use crate::context_manager::is_user_turn_boundary;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use std::sync::Arc;

mod approval;
mod elicitation;
mod inter_agent;
mod manual_compaction;
mod rollback;
mod shutdown;
mod submission;
mod thread_settings;
mod turn_start;

pub use shutdown::shutdown;
pub(super) use shutdown::shutdown_unpublished_session;
pub(super) use submission::*;
pub use crate::session::handlers::thread_settings::update_thread_settings;
pub(super) use turn_start::user_input_or_turn_inner;
pub use approval::patch_approval;
pub use elicitation::resolve_elicitation;
pub use rollback::thread_rollback;
use approval::ExecApprovalTail;
use approval::exec_approval;
use inter_agent::inter_agent_communication;
use manual_compaction::compact;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
