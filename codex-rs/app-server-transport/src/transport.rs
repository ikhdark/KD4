//! The shared transport event vocabulary: channel size, TransportEvent, ConnectionOrigin, connection IDs, outgoing serialization.

pub mod auth;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::QueuedOutgoingMessage;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::RequestId;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::error;

/// Size of the bounded channels used to communicate between tasks. The value
/// is a balance between throughput and memory usage - 128 messages should be
/// plenty for an interactive CLI.
pub const CHANNEL_CAPACITY: usize = 128;

mod remote_control;
mod stdio;
mod unix_socket;
mod websocket;
mod control_reserve;
mod ingress;
mod listen_url;

pub use remote_control::REMOTE_CONTROL_DISABLED_BY_REQUIREMENTS;
pub use remote_control::REMOTE_CONTROL_DISABLED_ENV_VAR;
pub use remote_control::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
pub use remote_control::REMOTE_CONTROL_WITHOUT_STATE_DB;
pub use remote_control::REMOTE_PREVIEW_FIELD_BYTES;
pub use remote_control::RemoteControlDisabledByRequirements;
pub use remote_control::RemoteControlEnableError;
pub use remote_control::RemoteControlHandle;
pub use remote_control::RemoteControlPolicy;
pub use remote_control::RemoteControlStartConfig;
pub use remote_control::RemoteControlStartupMode;
pub use remote_control::RemoteControlUnavailable;
pub use remote_control::observe_remote_response;
pub use remote_control::preview_remote_notification;
pub use remote_control::remote_control_response_size_error;
pub use remote_control::remote_control_retry_details;
pub use remote_control::remote_control_user_agent;
pub use remote_control::rpc_request_key_v1;
pub use remote_control::start_remote_control;
pub use remote_control::take_remote_control_disabled_env;
pub use stdio::note_stdio_output_retirement;
pub use stdio::start_stdio_connection;
pub use unix_socket::AppServerStartupLock;
pub use unix_socket::acquire_app_server_startup_lock;
pub use unix_socket::app_server_control_socket_path;
pub use unix_socket::app_server_startup_lock_path;
pub use unix_socket::prepare_control_socket_path;
pub use unix_socket::start_control_socket_acceptor;
pub use unix_socket::startup_cancelled;
pub use websocket::start_websocket_acceptor;
pub use websocket::start_websocket_acceptor_with_local_addr;
pub use websocket::validate_websocket_listener;
pub use control_reserve::ControlReserveSender;
pub use ingress::CONTROL_INGRESS_RESERVE;
pub use ingress::INGRESS_CAPACITY;
pub use ingress::MAX_CONTROL_REQUEST_BYTES;
pub use ingress::control_request_bytes;
pub use ingress::serialized_request_bytes_up_to;
pub use listen_url::AppServerTransport;
pub use listen_url::AppServerTransportParseError;
use ingress::INGRESS_BYTE_BUDGET;
use ingress::IngressFailure;
use ingress::MalformedRpc;
use ingress::count_ingress_message_bytes;
use ingress::enqueue_incoming_message_with_admission;
use ingress::enqueue_incoming_message_with_prepared_size;
use ingress::enqueue_request_rejection;
use ingress::forward_prepared_rpc;
use ingress::ingress_message_is_control;
use ingress::inspect_malformed_rpc;
use ingress::prepare_incoming_rpc;
use ingress::reject_malformed_rpc;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Debug)]
pub enum TransportEvent {
    ConnectionOpened {
        connection_id: ConnectionId,
        origin: ConnectionOrigin,
        writer: mpsc::Sender<QueuedOutgoingMessage>,
        disconnect_sender: Option<CancellationToken>,
    },
    ConnectionClosed {
        connection_id: ConnectionId,
    },
    RequestRejected {
        connection_id: ConnectionId,
        request_id: RequestId,
        error: JSONRPCErrorError,
    },
    IncomingMessage {
        connection_id: ConnectionId,
        message: JSONRPCMessage,
        // Released after the shared dispatcher transfers or consumes this message.
        _ingress_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionOrigin {
    Stdio,
    InProcess,
    WebSocket,
    RemoteControl,
}

static CONNECTION_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_connection_id() -> ConnectionId {
    ConnectionId(CONNECTION_ID_COUNTER.fetch_add(1, Ordering::Relaxed))
}

fn message_not_serialized(err: &impl std::fmt::Display) -> String {
    format!("Failed to serialize OutgoingMessage: {err}")
}

fn serialize_outgoing_message(outgoing_message: OutgoingMessage) -> Option<String> {
    match serde_json::to_string(&outgoing_message) {
        Ok(json) => Some(json),
        Err(err) => {
            error!("{}", message_not_serialized(&err));
            None
        }
    }
}
