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
        TimedOut => "timed_out",
        Cancelled => "cancelled",
        Interrupted => "interrupted",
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
            Self::Failure | Self::TimedOut => Some(NativeOperationOutcome::Failed),
            Self::Cancelled | Self::Interrupted => Some(NativeOperationOutcome::Cancelled),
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

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryOutcome {
    ProgressRestored,
    NoProgress,
    Failed,
}
