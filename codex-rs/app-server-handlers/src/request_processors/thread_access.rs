//! Thread operations shared by RPC processors. Admission and operation-specific
//! error handling stay with the calling request.

use super::Arc;
use super::CodexResult;
use super::CodexThread;
use super::ConnectionRequestId;
use super::JSONRPCErrorError;
use super::Op;
use super::OutgoingMessageSender;
use super::Result;
use super::ThreadId;
use super::ThreadManager;
use super::internal_error;
use super::invalid_request;
use codex_state::thread_not_found;

pub(super) fn parse_thread_id_for_request(thread_id: &str) -> Result<ThreadId, JSONRPCErrorError> {
    ThreadId::from_string(thread_id)
        .map_err(|err| invalid_request(format!("invalid thread id: {err}")))
}

pub(super) fn thread_not_loaded(thread: &impl std::fmt::Display) -> String {
    format!("thread not loaded: {thread}")
}

pub(super) async fn load_thread(
    thread_manager: &ThreadManager,
    thread_id: &str,
) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
    let thread_id = parse_thread_id_for_request(thread_id)?;
    let thread = thread_manager
        .get_thread(thread_id)
        .await
        .map_err(|_| invalid_request(thread_not_found(&thread_id)))?;
    Ok((thread_id, thread))
}

pub(super) async fn submit_core_op(
    outgoing: &OutgoingMessageSender,
    request_id: &ConnectionRequestId,
    thread: &CodexThread,
    op: Op,
) -> CodexResult<String> {
    // Rollback transfers its reservation immediately after enqueue; do not await again.
    thread
        .submit_with_trace(op, outgoing.request_trace_context(request_id).await)
        .await
}

pub(super) async fn set_app_server_client_info(
    thread: &CodexThread,
    app_server_client_name: Option<String>,
    app_server_client_version: Option<String>,
) -> Result<(), JSONRPCErrorError> {
    const MCP_ELICITATIONS_AUTO_DENY: bool = false;
    thread
        .set_app_server_client_info(
            app_server_client_name,
            app_server_client_version,
            MCP_ELICITATIONS_AUTO_DENY,
        )
        .await
        .map_err(|err| internal_error(format!("failed to set app server client info: {err}")))
}
