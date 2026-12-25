//! finish_client_request: retiring an answered client request before its active flag is dropped.

use codex_app_server_protocol_types::RequestId;
use crate::thread_state::ThreadState;
use crate::thread_state::resolve_server_request_on_thread_listener;
use crate::thread_status::ThreadWatchActiveGuard;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::error;

// Keep the active flag until the listener has retired the request (or failed to do so).
pub(super) async fn finish_client_request(
    thread_state: &Arc<Mutex<ThreadState>>,
    pending_request_id: Option<RequestId>,
    guard: ThreadWatchActiveGuard,
) {
    if let Some(pending_request_id) = pending_request_id
        && let Err(error) =
            resolve_server_request_on_thread_listener(thread_state, pending_request_id).await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling",
            ?error,
            "failed to resolve server request on thread listener"
        );
    }
    drop(guard);
}
