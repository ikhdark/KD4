//! The relay wire types.

mod advertised_version;
mod endpoints;

use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol_types::JSONRPCMessage;
use serde::Deserialize;
use serde::Serialize;
pub use advertised_version::remote_control_user_agent;
pub(super) use advertised_version::remote_control_app_server_version;
pub(super) use endpoints::RemoteControlTarget;
pub(super) use endpoints::normalize_remote_control_base_url;
pub(super) use endpoints::normalize_remote_control_url;

#[derive(Debug, Serialize)]
pub(super) struct EnrollRemoteServerRequest {
    pub(super) name: String,
    pub(super) os: &'static str,
    pub(super) arch: &'static str,
    pub(super) app_server_version: &'static str,
    pub(super) installation_id: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct EnrollRemoteServerResponse {
    pub(super) server_id: String,
    pub(super) environment_id: String,
    pub(super) remote_control_token: String,
    pub(super) expires_at: String,
}

#[derive(Debug, Serialize)]
pub(super) struct RefreshRemoteServerRequest {
    pub(super) server_id: String,
    pub(super) installation_id: String,
}

#[derive(Debug, Serialize)]
pub(super) struct StartRemoteControlPairingRequest {
    pub(super) manual_code: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct StartRemoteControlPairingResponse {
    pub(super) pairing_code: String,
    pub(super) manual_pairing_code: Option<String>,
    pub(super) server_id: String,
    pub(super) environment_id: String,
    pub(super) expires_at: String,
}

#[derive(Debug, Serialize)]
pub(super) struct RemoteControlPairingStatusRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pairing_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) manual_pairing_code: Option<String>,
}

#[derive(Clone)]
pub(super) enum RemoteControlPairingStatusCode {
    PairingCode(String),
    ManualPairingCode(String),
}

impl From<RemoteControlPairingStatusCode> for RemoteControlPairingStatusRequest {
    fn from(code: RemoteControlPairingStatusCode) -> Self {
        match code {
            RemoteControlPairingStatusCode::PairingCode(pairing_code) => Self {
                pairing_code: Some(pairing_code),
                manual_pairing_code: None,
            },
            RemoteControlPairingStatusCode::ManualPairingCode(manual_pairing_code) => Self {
                pairing_code: None,
                manual_pairing_code: Some(manual_pairing_code),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StreamId(pub String);

impl StreamId {
    pub fn new_random() -> Self {
        Self(uuid::Uuid::now_v7().to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientEvent {
    ClientMessage {
        message: JSONRPCMessage,
    },
    ClientMessageChunk {
        segment_id: usize,
        segment_count: usize,
        message_size_bytes: usize,
        message_chunk_base64: String,
    },
    /// Backend-generated acknowledgement for all server envelopes addressed to
    /// `client_id` and `stream_id` whose envelope `seq_id` is less than or equal
    /// to this ack's `seq_id`. Chunk acknowledgements carry `segment_id` so the
    /// sender can retain only the still-unacked wire chunks on reconnect.
    Ack {
        #[serde(skip_serializing_if = "Option::is_none")]
        segment_id: Option<usize>,
    },
    Ping,
    /// Close the addressed logical stream. A missing stream ID only addresses
    /// the stream assigned to this client, if there is one.
    ClientClosed,
    /// Local only: retire a route whose segmented upload could not be accepted.
    #[serde(skip)]
    ReassemblyRejected,
}

/// Reader replay, ingress ordering and client tracking must agree on which
/// logical stream generation a message can open or retire.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientStreamChange {
    Initialize,
    Close,
}

impl ClientEvent {
    pub(super) fn stream_change(&self) -> Option<ClientStreamChange> {
        match self {
            Self::ClientMessage {
                message: JSONRPCMessage::Request(request),
            } if request.method == "initialize" => Some(ClientStreamChange::Initialize),
            Self::ClientClosed | Self::ReassemblyRejected => Some(ClientStreamChange::Close),
            Self::ClientMessage { .. } | Self::ClientMessageChunk { .. } | Self::Ack { .. }
            | Self::Ping => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct ClientEnvelope {
    #[serde(flatten)]
    pub(crate) event: ClientEvent,
    #[serde(rename = "client_id")]
    pub(crate) client_id: ClientId,
    #[serde(rename = "stream_id", skip_serializing_if = "Option::is_none")]
    pub(crate) stream_id: Option<StreamId>,
    /// For `Ack`, this is the backend-generated per-stream cursor over
    /// `ServerEnvelope.seq_id`.
    #[serde(rename = "seq_id", skip_serializing_if = "Option::is_none")]
    pub(crate) seq_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PongStatus {
    Active,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    ServerMessage {
        message: Box<OutgoingMessage>,
    },
    ServerMessageChunk {
        segment_id: usize,
        segment_count: usize,
        message_size_bytes: usize,
        message_chunk_base64: String,
    },
    Pong {
        status: PongStatus,
    },
}

impl ServerEvent {
    pub(crate) fn segment_id(&self) -> Option<usize> {
        match self {
            Self::ServerMessageChunk { segment_id, .. } => Some(*segment_id),
            Self::ServerMessage { .. } | Self::Pong { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct ServerEnvelope {
    #[serde(flatten)]
    pub(crate) event: ServerEvent,
    #[serde(rename = "client_id")]
    pub(crate) client_id: ClientId,
    #[serde(rename = "stream_id")]
    pub(crate) stream_id: StreamId,
    #[serde(rename = "seq_id")]
    pub(crate) seq_id: u64,
}
