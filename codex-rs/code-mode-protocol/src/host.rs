//! Messages and local IPC framing for the code-mode host boundary.
//!
//! Protocol version 1 multiplexes session operations and delegate callbacks by
//! request ID over one ordered connection. Optional capabilities are negotiated
//! before sending extension fields; legacy peers retain the original V1 shape.

mod admission_limits;
mod catalog;
mod codec;
mod identifiers;
mod message;
mod negotiation;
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
pub use crate::host::negotiation::Capability;
pub use crate::host::negotiation::CapabilitySet;
pub use identifiers::DelegateRequestId;
pub use crate::host::negotiation::DuplicateCapability;
pub use identifiers::InvalidIdentifier;
pub use crate::host::negotiation::InvalidSupportedProtocolVersions;
pub use identifiers::MAX_SESSION_ID_BYTES;
pub use crate::host::negotiation::ProtocolVersion;
pub use identifiers::RecentIds;
pub use identifiers::RequestId;
pub use identifiers::SessionId;
pub use crate::host::negotiation::SupportedProtocolVersions;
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
