//! Owns admission of incoming RPC frames to the shared ingress queue.

use std::sync::Arc;

use codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::SERVER_OVERLOADED_RETRY;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::outgoing_message::ConnectionId;
use super::CHANNEL_CAPACITY;
use super::TransportEvent;
use super::control_reserve::ControlReserveSender;

pub const CONTROL_INGRESS_RESERVE: usize = 64;

/// Per-control-request ceiling. Each queue still accounts for its own envelope.
pub const MAX_CONTROL_REQUEST_BYTES: usize = 64 * 1024;

const REJECTION_INGRESS_RESERVE: usize = 64;

const MAX_REJECTION_ID_BYTES: usize = 64 * 1024;

// Clients write the request ID and method before the large params.
const REQUEST_ENVELOPE_PREFIX_BYTES: usize = 64 * 1024;

// A burst of small requests waits here instead of being refused. The shared
// byte budget, not this count, bounds what waiting requests may hold.
const ORDINARY_INGRESS_CAPACITY: usize = 8 * CHANNEL_CAPACITY;

pub const INGRESS_CAPACITY: usize =
    ORDINARY_INGRESS_CAPACITY + REJECTION_INGRESS_RESERVE + CONTROL_INGRESS_RESERVE;

impl ControlReserveSender<TransportEvent> {
    /// Normal disconnects must reach the processor even under backpressure.
    /// On transport shutdown still try once, but never block on a full queue.
    /// Only a dropped processor is an error; shutdown may retire a pending send.
    pub(super) async fn send_connection_closed(
        &self,
        connection_id: ConnectionId,
        transport_shutdown: &CancellationToken,
    ) -> Result<(), mpsc::error::SendError<TransportEvent>> {
        match self.sender.try_send(TransportEvent::ConnectionClosed { connection_id }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(event)) => Err(mpsc::error::SendError(event)),
            Err(mpsc::error::TrySendError::Full(event)) => tokio::select! {
                biased;
                _ = transport_shutdown.cancelled() => Ok(()),
                result = self.send_unreserved(event) => result,
            },
        }
    }
}

pub(super) fn prepare_incoming_rpc(payload: &str) -> Result<(JSONRPCMessage, usize), MalformedRpc> {
    let message = serde_json::from_str::<JSONRPCMessage>(payload)
        .map_err(|error| inspect_malformed_rpc(payload, &error))?;
    let bytes = count_ingress_message_bytes(&message);
    Ok((message, bytes))
}

pub(super) fn forward_prepared_rpc(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    prepared: Result<(JSONRPCMessage, usize), MalformedRpc>,
) -> bool {
    match prepared {
        Ok((message, bytes)) => enqueue_incoming_message_with_prepared_size(
            transport_event_tx,
            connection_id,
            message,
            bytes,
        ),
        Err(malformed) => {
            reject_malformed_rpc(transport_event_tx, connection_id, malformed).is_ok()
        }
    }
}

pub(super) const INVALID_REQUEST_ENVELOPE: &str = "Invalid request envelope";

/// Reject only a complete, unambiguous request envelope with a safe ID. The
/// wire protocol has no null-ID error, and a malformed reply must not provoke
/// an error reply to a coincidentally matching client request.
pub(super) struct MalformedRpc {
    category: serde_json::error::Category,
    pub(super) request_id: Option<RequestId>,
}

pub(super) fn inspect_malformed_rpc(payload: &str, error: &serde_json::Error) -> MalformedRpc {
    #[derive(serde::Deserialize)]
    struct RequestEnvelope {
        id: RequestId,
        #[serde(rename = "method")]
        _method: serde::de::IgnoredAny,
        #[serde(default, deserialize_with = "field_present")]
        result: bool,
        #[serde(default, deserialize_with = "field_present")]
        error: bool,
    }

    fn field_present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        serde::Deserialize::deserialize(deserializer).map(|_: serde::de::IgnoredAny| true)
    }

    let request_id = if !error.is_data() {
        request_id_from_start(payload.as_bytes())
    } else if payload
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .starts_with('{')
        && let Ok(envelope) = serde_json::from_str::<RequestEnvelope>(payload)
        && !envelope.result
        && !envelope.error
    {
        Some(envelope.id)
    } else {
        None
    };
    MalformedRpc {
        category: error.classify(),
        request_id,
    }
}

/// The ID of the request that `line` starts, if the envelope names the ID and
/// the method before the part that cannot be read. Replies and repeated keys
/// have no request to answer.
pub(super) fn request_id_from_start(line: &[u8]) -> Option<RequestId> {
    #[derive(Default)]
    struct Envelope {
        id: Option<RequestId>,
        method: bool,
        ambiguous: bool,
    }

    impl<'de> serde::de::Visitor<'de> for &mut Envelope {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an RPC envelope")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                let repeated = match key.as_str() {
                    "id" => self.id.replace(map.next_value()?).is_some(),
                    "method" => {
                        map.next_value::<serde::de::IgnoredAny>()?;
                        std::mem::replace(&mut self.method, true)
                    }
                    "result" | "error" => true,
                    _ => {
                        map.next_value::<serde::de::IgnoredAny>()?;
                        false
                    }
                };
                if repeated {
                    self.ambiguous = true;
                    return Ok(());
                }
            }
            Ok(())
        }
    }

    let mut envelope = Envelope::default();
    // The unreadable part ends this parse with an error; what came before it counts.
    let _ = serde::Deserializer::deserialize_map(
        &mut serde_json::Deserializer::from_slice(
            &line[..line.len().min(REQUEST_ENVELOPE_PREFIX_BYTES)],
        ),
        &mut envelope,
    );
    envelope
        .id
        .filter(|_| envelope.method && !envelope.ambiguous)
}

#[derive(Clone, Copy)]
pub(super) enum IngressFailure {
    Saturated,
    Closed,
    InvalidFrame,
}

pub(super) fn reject_malformed_rpc(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    malformed: MalformedRpc,
) -> Result<(), IngressFailure> {
    warn!(target: super::LOG_TARGET, ?connection_id, category = ?malformed.category, "malformed inbound RPC frame");
    let request_id = malformed.request_id.ok_or(IngressFailure::InvalidFrame)?;
    enqueue_request_rejection(
        transport_event_tx,
        connection_id,
        request_id,
        JSONRPCErrorError {
            code: INVALID_REQUEST_ERROR_CODE,
            message: INVALID_REQUEST_ENVELOPE.to_string(),
            data: None,
        },
    )
}

pub(super) const INGRESS_BYTE_BUDGET: usize = 128 * 1024 * 1024;

pub(super) fn count_ingress_message_bytes(message: &JSONRPCMessage) -> usize {
    serialized_request_bytes_up_to(message, INGRESS_BYTE_BUDGET)
}

pub(super) fn enqueue_incoming_message_with_prepared_size(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    message: JSONRPCMessage,
    bytes: usize,
) -> bool {
    enqueue_incoming_message_with_admission(
        transport_event_tx,
        connection_id,
        message,
        bytes,
    )
    .is_ok()
}

/// Returns whether a frame was admitted (as opposed to receiving a rejection).
pub(super) fn enqueue_incoming_message_with_admission(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    message: JSONRPCMessage,
    bytes: usize,
) -> Result<bool, IngressFailure> {
    use std::sync::LazyLock;
    use tokio::sync::Semaphore;
    // Shared by every external connection; ordinary traffic cannot borrow the
    // control byte budget any more than it can borrow reserved channel cells.
    static ORDINARY_BYTES: LazyLock<Arc<Semaphore>> =
        LazyLock::new(|| Arc::new(Semaphore::new(INGRESS_BYTE_BUDGET)));
    static CONTROL_BYTES: LazyLock<Arc<Semaphore>> =
        LazyLock::new(|| Arc::new(Semaphore::new(INGRESS_BYTE_BUDGET)));
    let control = ingress_message_is_control(&message, Some(bytes));
    let budget = if control { &CONTROL_BYTES } else { &ORDINARY_BYTES };
    let permit = u32::try_from(bytes.max(1))
        .ok()
        .filter(|_| bytes <= INGRESS_BYTE_BUDGET)
        .and_then(|bytes| Arc::clone(budget).try_acquire_many_owned(bytes).ok());
    let admitted_bytes = permit.is_some();
    let event = TransportEvent::IncomingMessage {
        connection_id,
        message,
        _ingress_permit: permit,
    };
    let result = if admitted_bytes {
        transport_event_tx.try_send_with_control_reserve(
            event,
            control,
            ingress_reserve(transport_event_tx),
        )
    } else {
        Err(mpsc::error::TrySendError::Full(event))
    };
    match result {
        Ok(()) => Ok(true),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(IngressFailure::Closed),
        Err(mpsc::error::TrySendError::Full(TransportEvent::IncomingMessage {
            connection_id,
            message: JSONRPCMessage::Request(request),
            ..
        })) => enqueue_request_rejection(
            transport_event_tx,
            connection_id,
            request.id,
            overloaded_error(
                OverloadReason::TransportIngress,
                SERVER_OVERLOADED_RETRY,
            ),
        )
        .map(|()| false),
        Err(mpsc::error::TrySendError::Full(_)) => {
            // Notifications cannot be rejected with an RPC error, and replies
            // must never be silently discarded. Explicitly retire this overloaded
            // connection rather than borrowing the interrupt reserve or blocking
            // the reader behind an unreserved send.
            warn!(target: super::LOG_TARGET, "closing connection {connection_id:?}: ingress cannot accept required message");
            Err(IngressFailure::Saturated)
        }
    }
}

pub(super) fn enqueue_request_rejection(
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    request_id: RequestId,
    error: JSONRPCErrorError,
) -> Result<(), IngressFailure> {
    // Only the RPC owner can claim the ID, including collisions with live
    // requests. Rejections may consume their own reserve, never control cells.
    // JSON quoting/escaping cannot make a UTF-8 string shorter. Skip a full
    // scan of a large ID if the raw string already exceeds the rejection bound.
    if matches!(&request_id, RequestId::String(id) if id.len() > MAX_REJECTION_ID_BYTES)
        || serialized_request_bytes_up_to(&request_id, MAX_REJECTION_ID_BYTES) > MAX_REJECTION_ID_BYTES
    {
        warn!(
            target: super::LOG_TARGET, ?connection_id,
            "closing connection: RPC rejection ID exceeds the ingress bound"
        );
        return Err(IngressFailure::InvalidFrame);
    }
    let reserve = if transport_event_tx.max_capacity() >= INGRESS_CAPACITY {
        CONTROL_INGRESS_RESERVE
    } else {
        0
    };
    match transport_event_tx.try_send_with_control_reserve(
        TransportEvent::RequestRejected {
            connection_id,
            request_id,
            error,
        },
        false,
        reserve,
    ) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(IngressFailure::Closed),
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!(
                target: super::LOG_TARGET, ?connection_id,
                "closing connection: ingress cannot accept RPC rejection"
            );
            Err(IngressFailure::Saturated)
        }
    }
}

/// Count a JSON envelope without allocating its wire representation. Stop as
/// soon as it exceeds the budget; serialization failures never gain admission.
pub fn serialized_request_bytes_up_to<T: serde::Serialize + ?Sized>(request: &T, limit: usize) -> usize {
    struct CountingWriter {
        bytes: usize,
        limit: usize,
    }

    impl std::io::Write for CountingWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.bytes = self.bytes.saturating_add(buffer.len());
            if self.bytes > self.limit {
                return Err(std::io::Error::other("request byte budget exceeded"));
            }
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = CountingWriter { bytes: 0, limit };
    serde_json::to_writer(&mut writer, request)
        .map(|()| writer.bytes)
        .unwrap_or(usize::MAX)
}

/// Which requests may use the reserve of a queue: the method must be a control
/// method and the request must fit `MAX_CONTROL_REQUEST_BYTES`. Returns the size
/// of a request that may. `size_up_to` receives the limit it may stop counting at.
pub fn control_request_bytes(
    method_is_control: bool,
    size_up_to: impl FnOnce(usize) -> usize,
) -> Option<usize> {
    method_is_control
        .then(|| size_up_to(MAX_CONTROL_REQUEST_BYTES))
        .filter(|bytes| *bytes <= MAX_CONTROL_REQUEST_BYTES)
}

pub(super) fn ingress_message_is_control(message: &JSONRPCMessage, bytes: Option<usize>) -> bool {
    match message {
        JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_) => true,
        JSONRPCMessage::Notification(notification) => notification.method == "initialized",
        // JSONRPCMessage is untagged: for a request, the admission count is
        // also the serialized size of the inner request envelope.
        JSONRPCMessage::Request(request) => {
            control_request_bytes(
                codex_app_server_protocol_types::client_request_is_control(&request.method),
                |limit| bytes.unwrap_or_else(|| serialized_request_bytes_up_to(request, limit)),
            )
            .is_some()
        }
    }
}

fn ingress_reserve(sender: &ControlReserveSender<TransportEvent>) -> usize {
    if sender.max_capacity() >= INGRESS_CAPACITY {
        REJECTION_INGRESS_RESERVE + CONTROL_INGRESS_RESERVE
    } else {
        0
    }
}
