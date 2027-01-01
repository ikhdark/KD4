//! Messages and local IPC framing for the code-mode host boundary.
//!
//! The protocol multiplexes session operations and delegate callbacks by
//! request ID over one ordered connection. Both programs are built and installed
//! together, so the hello only checks that they speak the same version.

mod admission_limits;
mod catalog;
mod codec;
mod identifiers;
mod message;
mod payload;
mod request_kind;

pub use catalog::WireToolCatalog;
pub use catalog::WireToolDefinition;
pub use catalog::WireToolDefinitions;
pub use catalog::WireToolKind;
pub use catalog::WireToolName;
pub use catalog::retained_tool_catalog_bytes;
pub use codec::EncodedFrame;
pub use codec::FramedReader;
pub use codec::FramedWriter;
pub use codec::MAX_FRAME_BYTES;
pub use identifiers::DelegateRequestId;
pub use identifiers::InvalidIdentifier;
pub use identifiers::MAX_SESSION_ID_BYTES;
pub use identifiers::ProtocolVersion;
pub use identifiers::RecentIds;
pub use identifiers::RequestId;
pub use identifiers::SessionId;
pub use message::ClientHello;
pub use message::ClientToHost;
pub use message::DelegateRequest;
pub use message::DelegateResponse;
pub use message::HandshakeRejectReason;
pub use message::HostHello;
pub use message::HostRequest;
pub use message::HostResponse;
pub use message::HostToClient;
pub use message::WireResult;
pub use payload::WireCellId;
pub use payload::WireContentItem;
pub use payload::WireExecuteRequest;
pub use payload::WireImageDetail;
pub use payload::WireNestedParentJoin;
pub use payload::WireNestedToolCall;
pub use payload::WireRuntimeResponse;
pub use payload::WireWaitOutcome;
pub use payload::WireWaitRequest;
pub use admission_limits::ControlStatus;
pub use admission_limits::HostRequestError;
pub use admission_limits::MAX_CONTROL_REQUESTS;
pub use admission_limits::MAX_IN_FLIGHT_REQUESTS;
pub use admission_limits::MAX_OPEN_SESSIONS;
pub use admission_limits::MAX_PENDING_DELEGATE_REQUESTS;
pub use admission_limits::REQUEST_CAPACITY;
pub use admission_limits::SESSION_OPEN_CAPACITY;
pub use request_kind::RequestKind;

crate::status::wire_status!(LifecycleStage {
    Spawned => "spawned",
    HandshakeReady => "handshake_ready",
    OpenQueued => "open_queued",
    OpenReceived => "open_received",
    OpenInitialized => "open_initialized",
    OpenAcknowledged => "open_acknowledged",
});

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestedParentGap {
    NoPendingSuspension,
    Cancelled,
    TimingUnavailable,
}

/// A close observation expired while storage remains owned. Unlike a terminal
/// host error, this response permits observing the same session's close again.
pub const SESSION_SHUTDOWN_PENDING: &str =
    "code-mode session shutdown pending; storage remains owned";
