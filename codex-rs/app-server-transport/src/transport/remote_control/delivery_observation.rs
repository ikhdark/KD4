//! Owns what the journal records about a message on its way to a remote client.

use super::notification_window::NotificationEvent;
use super::notification_window::NotificationWindow;
use super::protocol::ClientId;
use super::protocol::StreamId;
use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol_types::RequestId;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

/// One connection's stream as the journal names it.
pub(super) struct StreamObservation {
    stream_key: Arc<str>,
    window: Arc<NotificationWindow>,
}

impl StreamObservation {
    pub(super) fn new(client: &ClientId, stream: &StreamId, connection_id: u64) -> Option<Self> {
        let stream_key = stream_key(client, stream)?;
        let window = Arc::new(NotificationWindow::new(Arc::clone(&stream_key), connection_id));
        Some(Self { stream_key, window })
    }

    /// Records that `queued` left the writer queue and returns what follows it.
    pub(super) fn dequeued(
        &self,
        queued: &crate::outgoing_message::QueuedOutgoingMessage,
        connection_id: u64,
        bytes: usize,
    ) -> MessageObservation {
        let message_id = queued.remote_observation_id;
        let message = MessageObservation {
            stream_key: Arc::clone(&self.stream_key),
            window: message_id.is_none().then(|| Arc::clone(&self.window)),
            message_id,
        };
        if let OutgoingMessage::AppServerNotification(notification) = &queued.message
            && message_id.is_none()
        {
            self.window.add(NotificationEvent::Dequeued {
                category: notification.to_string(),
                bytes,
                queue_wait: queued.remote_offered_at.map(|at| at.elapsed()),
            });
        } else {
            message.frame(/*seq_id*/ 0, /*segment_id*/ None).record("mobile_response_dequeued", || {
                let mut facts = response_observation(&queued.message);
                facts["connection_id"] = connection_id.into();
                facts["bytes"] = serde_json::json!(bytes);
                facts
            });
        }
        message
    }

    pub(super) fn client_ping(&self) {
        self.window.add(NotificationEvent::ClientPing);
    }
}

/// How the journal follows one message: frame by frame, or in its stream's window.
#[derive(Clone)]
pub(super) struct MessageObservation {
    stream_key: Arc<str>,
    window: Option<Arc<NotificationWindow>>,
    message_id: Option<uuid::Uuid>,
}

impl MessageObservation {
    /// The answer to a client whose stream this server does not know.
    pub(super) fn unknown_client(client: &ClientId, stream: &StreamId) -> Option<Self> {
        Some(Self { stream_key: stream_key(client, stream)?, window: None, message_id: None })
    }

    pub(super) fn frame(&self, seq_id: u64, segment_id: Option<usize>) -> DeliveryObservation {
        DeliveryObservation { message: self.clone(), seq_id, segment_id }
    }
}

/// Content-free custody observations of one frame. A relay ACK is not phone UI proof.
#[derive(Clone)]
pub(super) struct DeliveryObservation {
    message: MessageObservation,
    seq_id: u64,
    segment_id: Option<usize>,
}

impl DeliveryObservation {
    /// Journals a boundary that only a message followed frame by frame reports.
    pub(super) fn record(&self, kind: &str, facts: impl FnOnce() -> serde_json::Value) {
        if self.message.window.is_some() {
            return;
        }
        let mut facts = facts();
        let Some(data) = facts.as_object_mut() else { return; };
        data.insert("stream_key_sha256".into(), (*self.message.stream_key).into());
        data.insert("seq_id".into(), self.seq_id.into());
        data.insert("segment_id".into(), self.segment_id.into());
        if let Some(id) = self.message.message_id {
            data.insert("message_observation_id".into(), serde_json::json!(id));
        }
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }

    pub(super) fn flushed(&self, buffer_age: Duration, facts: impl FnOnce() -> serde_json::Value) {
        self.settle("mobile_transport_flushed", |seq_id| NotificationEvent::Flushed { seq_id, buffer_age }, facts);
    }

    pub(super) fn not_flushed(&self, facts: impl FnOnce() -> serde_json::Value) {
        self.settle("mobile_transport_flush_not_completed", |seq_id| NotificationEvent::NotFlushed { seq_id }, facts);
    }

    pub(super) fn acknowledged(&self, since_buffered: Duration, facts: impl FnOnce() -> serde_json::Value) {
        self.settle("mobile_transport_acknowledged", |seq_id| NotificationEvent::Acknowledged { seq_id, since_buffered }, facts);
    }

    fn settle(
        &self,
        kind: &str,
        event: impl FnOnce(u64) -> NotificationEvent,
        facts: impl FnOnce() -> serde_json::Value,
    ) {
        match &self.message.window {
            Some(window) => window.add(event(self.seq_id)),
            None => self.record(kind, facts),
        }
    }
}

fn stream_key(client: &ClientId, stream: &StreamId) -> Option<Arc<str>> {
    if !codex_protocol::timing::observations::enabled() { return None; }
    let bytes = serde_json::to_vec(&(client, stream)).ok()?;
    Some(digest_key(&bytes).into())
}
fn digest_key(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// v1 is a digest of the serialized, typed JSON-RPC ID, including string quotes.
pub fn rpc_request_key_v1(id: &RequestId) -> String {
    let bytes = serde_json::to_vec(id).unwrap_or_default();
    digest_key(&bytes)
}

pub(super) fn response_observation(message: &OutgoingMessage) -> serde_json::Value {
    let (id, error_code) = match message {
        OutgoingMessage::Response(response) => (&response.id, None),
        OutgoingMessage::Error(error) => (&error.id, Some(error.error.code)),
        OutgoingMessage::Request(request) => return serde_json::json!({
            "message_kind":"server_request", "message_category":request.method(),
        }),
        OutgoingMessage::AppServerNotification(notification) => {
            use codex_app_server_protocol_types::ServerNotification as N;
            let (thread, turn): (Option<&str>, Option<&str>) = match notification {
                N::ThreadNameUpdated(n) => (Some(&n.thread_id), None),
                N::TurnStarted(n) => (Some(&n.thread_id), Some(&n.turn.id)),
                N::TurnCompleted(n) => (Some(&n.thread_id), Some(&n.turn.id)),
                N::ItemStarted(n) => (Some(&n.thread_id), Some(&n.turn_id)),
                N::ItemCompleted(n) => (Some(&n.thread_id), Some(&n.turn_id)),
                _ => (None, None),
            };
            let key = |id: &str| digest_key(id.as_bytes());
            return serde_json::json!({
                "message_kind":"notification", "message_category":notification.to_string(),
                "thread_key_sha256":thread.map(key), "turn_key_sha256":turn.map(key),
            });
        }
    };
    serde_json::json!({"message_kind":if error_code.is_some() { "error" } else { "response" },
        "request_key_sha256":rpc_request_key_v1(id), "request_key_version":1, "error_code":error_code})
}

/// Timestamp a response at a named output boundary without retaining content.
pub fn observe_remote_response(kind: &str, connection_id: u64, message: &OutgoingMessage) {
    if codex_protocol::timing::observations::enabled()
        && matches!(message, OutgoingMessage::Response(_) | OutgoingMessage::Error(_))
    {
        let mut facts = response_observation(message);
        facts["connection_id"] = connection_id.into();
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }
}
