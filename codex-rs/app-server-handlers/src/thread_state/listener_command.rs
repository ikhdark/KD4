//! Owns work sent to a thread's listener so it stays ordered with events.

use std::sync::Arc;

use codex_app_server_protocol_types::RequestId;
use codex_protocol::protocol::RolloutItem;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::outgoing_message::ConnectionRequestId;
use super::ThreadState;

pub(crate) const THREAD_LISTENER_COMMAND_CAPACITY: usize = 256;

pub(crate) struct PendingThreadResumeRequest {
    pub(crate) request_id: ConnectionRequestId,
    /// Told if the listener ends before it can answer. Dropped once the answer is its own.
    pub(crate) hand_back: oneshot::Sender<()>,
    pub(crate) history_items: Option<Vec<RolloutItem>>,
    pub(crate) history_generation: u64,
    pub(crate) listener_generation: u64,
    pub(crate) dynamic_tool_executor: bool,
    pub(crate) thread_summary: codex_app_server_protocol_types::Thread,
    /// Runs once the connection is subscribed and has its answer.
    pub(crate) on_subscribed: Box<dyn FnOnce() + Send>,
    pub(crate) include_turns: bool,
    pub(crate) initial_turns_page:
        Option<codex_app_server_protocol_types::ThreadResumeInitialTurnsPageParams>,
}

// ThreadListenerCommand is used to perform operations in the context of the thread listener, for serialization purposes.
pub(crate) enum ThreadListenerCommand {
    // SendThreadResumeResponse is used to resume an already running thread by sending the thread's history to the client and atomically subscribing for new updates.
    SendThreadResumeResponse(Box<PendingThreadResumeRequest>),
    // ResolveServerRequest is used to notify the client that the request has been resolved.
    // It is executed in the thread listener's context to ensure that the resolved notification is ordered with regard to the request itself.
    ResolveServerRequest {
        request_id: RequestId,
        completion_tx: oneshot::Sender<()>,
    },
}

pub(crate) type ThreadListenerCommandRoute =
    (mpsc::Sender<ThreadListenerCommand>, CancellationToken);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolveServerRequestFailure {
    ListenerNotRunning,
    ListenerClosed,
    CompletionDropped,
    DeliveryTimedOut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolveServerRequestError {
    pub(crate) request_id: RequestId,
    pub(crate) failure: ResolveServerRequestFailure,
}

pub(crate) fn thread_listener_command_channel() -> (
    mpsc::Sender<ThreadListenerCommand>,
    mpsc::Receiver<ThreadListenerCommand>,
) {
    mpsc::channel(THREAD_LISTENER_COMMAND_CAPACITY)
}

pub(crate) async fn resolve_server_request_on_thread_listener(
    thread_state: &Arc<Mutex<ThreadState>>,
    request_id: RequestId,
) -> Result<(), ResolveServerRequestError> {
    fn unresolved(
        request_id: RequestId,
        failure: ResolveServerRequestFailure,
    ) -> ResolveServerRequestError {
        ResolveServerRequestError {
            request_id,
            failure,
        }
    }

    let (completion_tx, completion_rx) = oneshot::channel();
    let listener_command_tx = {
        let state = thread_state.lock().await;
        state.listener_command_route()
    };
    let Some((listener_command_tx, cancellation)) = listener_command_tx else {
        return Err(unresolved(
            request_id,
            ResolveServerRequestFailure::ListenerNotRunning,
        ));
    };

    let unresolved_request_id = request_id.clone();
    let deadline = tokio::time::Instant::now() + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
    let sent = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = tokio::time::sleep_until(deadline) => {
            return Err(unresolved(unresolved_request_id, ResolveServerRequestFailure::DeliveryTimedOut));
        }
        result = listener_command_tx.send(ThreadListenerCommand::ResolveServerRequest {
            request_id,
            completion_tx,
        }) => result.is_ok(),
    };
    if !sent {
        return Err(unresolved(
            unresolved_request_id,
            ResolveServerRequestFailure::ListenerClosed,
        ));
    }

    let completed = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = tokio::time::sleep_until(deadline) => {
            return Err(unresolved(unresolved_request_id, ResolveServerRequestFailure::DeliveryTimedOut));
        }
        result = completion_rx => result.is_ok(),
    };
    if !completed {
        return Err(unresolved(
            unresolved_request_id,
            ResolveServerRequestFailure::CompletionDropped,
        ));
    }
    Ok(())
}
