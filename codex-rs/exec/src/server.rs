//! Translate between exec's noninteractive policy and the in-process app-server protocol.

mod notifications;
mod server_requests;

use codex_app_server::in_process::InProcessClientHandle;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ThreadUnsubscribeParams;
use codex_app_server_protocol_types::ThreadUnsubscribeResponse;

pub(super) use notifications::lagged_event_warning_message;
pub(super) use notifications::prepare_server_notification;
pub(super) use notifications::should_process_notification;
pub(super) use server_requests::handle_server_request;

pub(super) struct RequestIdSequencer {
    next: i64,
}

impl RequestIdSequencer {
    pub(super) fn new() -> Self {
        Self { next: 1 }
    }

    pub(super) fn next(&mut self) -> RequestId {
        let id = self.next;
        self.next += 1;
        RequestId::from(id)
    }
}

/// Start/resume can require client input before returning. Service requests with
/// exec's existing noninteractive policy; retain all notifications for the normal loop.
pub(super) async fn send_bootstrap_request_with_response<T: serde::de::DeserializeOwned>(
    client: &mut InProcessClientHandle,
    events: &mut std::collections::VecDeque<InProcessServerEvent>,
    request: ClientRequest,
    method: &str,
) -> Result<T, String> {
    let sender = client.sender();
    let pending = sender.request_typed::<T>(request);
    tokio::pin!(pending);
    loop {
        tokio::select! {
            result = &mut pending => return result.map_err(|error| format!("{method}: {error}")),
            event = client.next_event() => match event {
                Some(InProcessServerEvent::ServerRequest(request)) => {
                    let mut error_seen = false;
                    handle_server_request(client, request, &mut error_seen).await;
                    if error_seen { return Err(format!("{method}: startup client request failed")); }
                }
                Some(event) => events.push_back(event),
                None => return Err(format!("{method}: app-server event stream closed during initialization")),
            },
        }
    }
}

pub(super) async fn send_request_with_response<T>(
    client: &InProcessClientHandle,
    request: ClientRequest,
    method: &str,
) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    client.sender().request_typed(request).await.map_err(|err| {
        if method.is_empty() {
            err.to_string()
        } else {
            format!("{method}: {err}")
        }
    })
}

pub(super) async fn request_shutdown(
    client: &InProcessClientHandle,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
) -> Result<(), String> {
    let request = ClientRequest::ThreadUnsubscribe {
        request_id: request_ids.next(),
        params: ThreadUnsubscribeParams {
            thread_id: thread_id.to_string(),
        },
    };
    send_request_with_response::<ThreadUnsubscribeResponse>(client, request, "thread/unsubscribe")
        .await
        .map(|_| ())
}
