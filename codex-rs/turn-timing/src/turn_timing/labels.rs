//! Closed timing labels shared by native producers and retained JSON projections.
//! Parse only at a string boundary. Unknown labels are not a known failure,
//! cancellation, successful operation or other positive evidence.

macro_rules! timing_label {
    ($vis:vis enum $name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
        $vis enum $name {
            $(#[serde(rename = $label)] $variant),+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }

            pub fn from_wire(value: &str) -> Option<Self> {
                match value {
                    $($label => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

timing_label! {
    pub enum ToolDispatchOutcome {
        Success => "success",
        Failure => "failure",
        Failed => "failed",
        Error => "error",
        TimedOut => "timed_out",
        Cancelled => "cancelled",
        Interrupted => "interrupted",
        Aborted => "aborted",
        Fatal => "fatal",
        Blocked => "blocked",
        Yielded => "yielded",
        Skipped => "skipped",
    }
}

timing_label! {
    pub enum NativeOperationOutcome {
        Success => "success",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

impl ToolDispatchOutcome {
    // The operation inventory normalizes more labels than the wall clock
    // counts as failures. Never infer an operation result from a yield.
    pub(super) fn operation(self) -> Option<NativeOperationOutcome> {
        match self {
            Self::Success => Some(NativeOperationOutcome::Success),
            Self::Failure | Self::Failed | Self::Error | Self::TimedOut => Some(NativeOperationOutcome::Failed),
            Self::Aborted | Self::Cancelled | Self::Interrupted => Some(NativeOperationOutcome::Cancelled),
            Self::Fatal | Self::Blocked | Self::Yielded | Self::Skipped => None,
        }
    }
}

timing_label! {
    pub enum NativeOperationKind {
        Read => "read",
        Command => "command",
    }
}

timing_label! {
    pub enum CausalAgentKind {
        Spawn => "spawn",
        Join => "join",
    }
}

timing_label! {
    pub enum ResponseQueueStage {
        ApiToMapper => "api_to_mapper",
        MapperToTurn => "mapper_to_turn",
    }
}

timing_label! {
    pub(super) enum DependencyRelation {
        Awaits => "awaits",
        EmittedBy => "emitted_by",
        NestedEmittedBy => "nested_emitted_by",
        ConsumesToolResult => "consumes_tool_result",
        NestedConsumesToolResult => "nested_consumes_tool_result",
        ContinuesGeneration => "continues_generation",
    }
}

timing_label! {
    pub(super) enum WorkKind {
        Implementation => "implementation",
        Rework => "rework",
        Other => "other",
    }
}

timing_label! {
    pub(super) enum Necessity {
        Required => "required",
        Unnecessary => "unnecessary",
        Unknown => "unknown",
    }
}

timing_label! {
    pub(super) enum AttemptRetention {
        Complete => "complete",
        Incomplete => "incomplete",
    }
}

timing_label! {
    pub enum NestedParentGap {
        NoPendingSuspension => "nested_parent_no_pending_suspension",
        Cancelled => "nested_parent_join_cancelled",
        TimingUnavailable => "nested_parent_join_timing_unavailable",
        Ambiguous => "ambiguous_nested_parent_join",
    }
}

timing_label! {
    pub(super) enum ParentJoinBasis {
        ResumedByNestedResult => "runtime_resumed_by_nested_result",
        TopLevelPromiseSettled => "runtime_top_level_promise_settled",
    }
}

timing_label! {
    pub(super) enum TraceEvent {
        TurnStarted => "turn_started",
        ToolRequested => "tool_requested",
        ToolResult => "tool_result",
        TurnClosed => "turn_closed",
        ChunkReceived => "chunk_received",
        ChunkProduced => "chunk_produced",
        TurnTerminal => "turn_terminal",
    }
}

timing_label! {
    pub(super) enum RetryPhase {
        Planned => "planned",
        Executed => "executed",
        NotExecuted => "not_executed",
    }
}

timing_label! {
    pub(super) enum RecoveryOutcome {
        ProgressRestored => "progress_restored",
        NoProgress => "no_progress",
        Failed => "failed",
    }
}

// Connector endpoints are distinct from the open application-phase labels.
timing_label! {
    pub(super) enum ConnectorIntervalPhase {
        DnsLookup => "dns_lookup",
        TcpConnect => "tcp_connect",
        TlsHandshake => "tls_handshake",
        RequestUpload => "request_upload",
        ResponseDownload => "response_download",
        TcpRoundTrip => "tcp_round_trip",
        SocketRead => "socket_read",
        SocketWrite => "socket_write",
        SocketCaptureOverflow => "socket_capture_overflow",
        ProxyConnect => "proxy_connect",
        WebsocketUpgrade => "websocket_upgrade",
        Unsupported => "unsupported_connector_phase",
    }
}
