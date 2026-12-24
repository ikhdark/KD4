//! Messages and local IPC framing for the code-mode host boundary.
//!
//! Protocol version 1 multiplexes session operations and delegate callbacks by
//! request ID over one ordered connection. Optional capabilities are negotiated
//! before sending extension fields; legacy peers retain the original V1 shape.

mod catalog;
mod codec;
mod identifiers;
mod message;
mod payload;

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
pub use identifiers::Capability;
pub use identifiers::CapabilitySet;
pub use identifiers::DelegateRequestId;
pub use identifiers::DuplicateCapability;
pub use identifiers::InvalidIdentifier;
pub use identifiers::InvalidSupportedProtocolVersions;
pub use identifiers::MAX_SESSION_ID_BYTES;
pub use identifiers::ProtocolVersion;
pub use identifiers::RecentIds;
pub use identifiers::RequestId;
pub use identifiers::SessionId;
pub use identifiers::SupportedProtocolVersions;
pub use message::ClientHello;
pub use message::ClientHelloError;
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

crate::status::wire_status!(LifecycleStage {
    Spawned => "spawned",
    HandshakeReady => "handshake_ready",
    OpenQueued => "open_queued",
    OpenReceived => "open_received",
    OpenInitialized => "open_initialized",
    OpenAcknowledged => "open_acknowledged",
});

#[derive(Clone, Copy)]
pub enum RequestKind {
    OpenSession,
    Execute,
    Wait,
    Terminate,
    ShutdownSession,
}

impl From<&HostRequest> for RequestKind {
    fn from(request: &HostRequest) -> Self {
        match request {
            HostRequest::OpenSession { .. } => Self::OpenSession,
            HostRequest::Execute { .. } => Self::Execute,
            HostRequest::Wait { .. } => Self::Wait,
            HostRequest::Terminate { .. } => Self::Terminate,
            HostRequest::ShutdownSession { .. } => Self::ShutdownSession,
        }
    }
}

impl RequestKind {
    pub fn is_control(self) -> bool {
        match self {
            Self::Terminate | Self::ShutdownSession => true,
            Self::OpenSession | Self::Execute | Self::Wait => false,
        }
    }

    /// Open cancellation is handled by the client after observing admission.
    pub fn is_host_cancellable(self) -> bool {
        match self {
            Self::Execute | Self::Wait => true,
            Self::OpenSession | Self::Terminate | Self::ShutdownSession => false,
        }
    }
}

/// Operation requests a V1 host runs at once; it rejects requests beyond this.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 256;
/// Pre-admission refusal. An automatic termination can retry this exact V1
/// response; a refused session close instead reports SESSION_SHUTDOWN_PENDING.
pub const REQUEST_CAPACITY: &str = "code-mode host has too many in-flight requests";
/// Additional operation capacity for termination and session shutdown.
pub const MAX_CONTROL_REQUESTS: usize = 16;
/// Delegate requests a V1 host leaves awaiting client responses at once;
/// further nested calls fail inside the host without reaching the client.
pub const MAX_PENDING_DELEGATE_REQUESTS: usize = 256;
/// Per-host bound on retained session storage, independent of active cells.
pub const MAX_OPEN_SESSIONS: usize = 256;
/// The host rejected an open before admitting that session. The client may
/// open it on another host without replaying a cell. Keep the V1 wire text.
pub const SESSION_OPEN_CAPACITY: &str = "code-mode host has too many open sessions";
pub const TOOL_CATALOG_CAPABILITY: &str = "tool-catalog-v1";
pub const NAMED_STATE_CAPABILITY: &str = "named-state-v1";
pub const RECEIPT_RECOVERY_CAPABILITY: &str = "terminal-receipt-recovery-v1";
pub const CAUSAL_INPUTS_CAPABILITY: &str = "causal-tool-inputs-v1";
pub const NESTED_PARENT_JOIN_CAPABILITY: &str = "nested-parent-join-v1";
pub const NESTED_PARENT_GAP_CAPABILITY: &str = "nested-parent-gap-v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestedParentGap {
    NoPendingSuspension,
    Cancelled,
    TimingUnavailable,
}
pub const TIMEOUT_PAUSE_CAPABILITY: &str = "human-wait-timeout-pause-v1";

impl CapabilitySet {
    /// Features implemented by both V1 peers. The client offers them as
    /// optional; the host acknowledges only the intersection with its peer.
    pub fn supported_v1() -> Result<Self, String> {
        let feature = |name: &str| Capability::new(name).map_err(|err| err.to_string());
        Self::try_new([
            feature(TOOL_CATALOG_CAPABILITY)?,
            feature(NAMED_STATE_CAPABILITY)?,
            feature(RECEIPT_RECOVERY_CAPABILITY)?,
            feature(CAUSAL_INPUTS_CAPABILITY)?,
            feature(NESTED_PARENT_JOIN_CAPABILITY)?,
            feature(NESTED_PARENT_GAP_CAPABILITY)?,
            feature(HostRequest::INTERRUPT_CAUSE_CAPABILITY)?,
            feature(crate::OUTPUT_ATTRIBUTION_CAPABILITY)?,
            feature(TIMEOUT_PAUSE_CAPABILITY)?,
        ])
        .map_err(|err| err.to_string())
    }

    pub fn contains_name(&self, name: &str) -> Result<bool, InvalidIdentifier> {
        Ok(self.contains(&Capability::new(name)?))
    }
}

/// A close observation expired while storage remains owned. Unlike a terminal
/// host error, this response permits observing the same session's close again.
pub const SESSION_SHUTDOWN_PENDING: &str =
    "code-mode session shutdown pending; storage remains owned";
