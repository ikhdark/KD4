//! Owns what a failed MCP call reports about effects.

use std::time::Duration;

use codex_protocol::mcp::CallToolResult;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::telemetry::McpCallMetricOutcome;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum McpFailureState {
    NotAdmitted,
    DispatchAttempted,
    ResponseReceived,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum McpFailurePhase {
    CatalogContractChanged,
    CatalogUnavailable,
    ApprovalDeclined,
    ApprovalCancelled,
    ApprovalClientUnavailable,
    ApprovalMissingResponse,
    ApprovalInvalidResponse,
    CancelledAfterDispatchAttempt,
    CancelledBeforeDispatch,
    CatalogChangedDuringApproval,
    AuthorityChangedDuringApproval,
    RequestMetadata,
    OutputContract,
    Transport,
    CallWithoutValidResponse,
    CallNotAdmitted,
    ResponseFailure,
}

impl McpFailurePhase {
    fn dispatch(self) -> McpFailureState {
        match self {
            Self::CancelledAfterDispatchAttempt | Self::Transport | Self::CallWithoutValidResponse => {
                McpFailureState::DispatchAttempted
            }
            Self::OutputContract | Self::ResponseFailure => McpFailureState::ResponseReceived,
            Self::CatalogContractChanged
            | Self::CatalogUnavailable
            | Self::ApprovalDeclined
            | Self::ApprovalCancelled
            | Self::ApprovalClientUnavailable
            | Self::ApprovalMissingResponse
            | Self::ApprovalInvalidResponse
            | Self::CancelledBeforeDispatch
            | Self::CatalogChangedDuringApproval
            | Self::AuthorityChangedDuringApproval
            | Self::RequestMetadata
            | Self::CallNotAdmitted => McpFailureState::NotAdmitted,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct McpFailure {
    code: ToolFailureCode,
    phase: McpFailurePhase,
}

impl McpFailure {
    pub(super) fn new(code: ToolFailureCode, phase: McpFailurePhase) -> Self {
        Self { code, phase }
    }

    // Dropping an in-flight request stops local work; MCP does not acknowledge remote cancellation.
    pub(super) fn cancelled(dispatched: bool) -> (&'static str, Self) {
        if dispatched {
            (
                "MCP tool call cancellation requested; remote completion status is unknown",
                Self::new(ToolFailureCode::Cancelled, McpFailurePhase::CancelledAfterDispatchAttempt),
            )
        } else {
            (
                "MCP tool call aborted by user before dispatch; the remote tool was not invoked",
                Self::new(ToolFailureCode::Cancelled, McpFailurePhase::CancelledBeforeDispatch),
            )
        }
    }

    pub(super) fn into_tool_failure(self, owner_call_id: &str, server: &str, tool: &str) -> ToolFailure {
        let dispatch = self.phase.dispatch();
        let mut failure = match dispatch {
            McpFailureState::NotAdmitted => {
                let mut failure = ToolFailure::no_effects(self.code, "MCP tools/call was not dispatched.");
                failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
                failure
            }
            McpFailureState::DispatchAttempted => ToolFailure::new(
                self.code,
                "MCP dispatch was attempted; remote completion and effects are unknown.",
            ),
            McpFailureState::ResponseReceived => ToolFailure::new(
                self.code,
                "MCP responded, but the failure does not establish remote effects.",
            )
            .with_completed_execution(),
        };
        if failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown {
            failure.safe_next_actions = vec![
                "Check the originating MCP operation and reconcile external state before retrying. Do not automatically replay it.".into(),
            ];
        }
        // This identity is for reconciliation; the adapter has no remote
        // status/recovery tool it can authorize or advertise here.
        failure.details = Some(serde_json::json!({
            "owner_call_id": owner_call_id,
            "server": server,
            "tool": tool,
            "dispatch": dispatch,
            "phase": self.phase,
        }));
        failure
    }
}

pub(super) struct McpToolCallOutcome {
    pub(super) result: Result<CallToolResult, String>,
    pub(super) failure: Option<McpFailure>,
    pub(super) duration: Duration,
    pub(super) metric: McpCallMetricOutcome,
    pub(super) metric_duration: Option<Duration>,
}

impl McpToolCallOutcome {
    pub(super) fn skipped(message: String, failure: McpFailure) -> Self {
        Self {
            result: Err(message),
            failure: Some(failure),
            duration: Duration::ZERO,
            // A stale catalog on entry is not an MCP request failure.
            metric: match failure.phase {
                McpFailurePhase::CatalogContractChanged | McpFailurePhase::CatalogUnavailable => {
                    McpCallMetricOutcome::StaleCatalog
                }
                _ => McpCallMetricOutcome::RequestFailure,
            },
            metric_duration: None,
        }
    }

    pub(super) fn cancelled(duration: Duration, dispatched: bool) -> Self {
        let (message, failure) = McpFailure::cancelled(dispatched);
        Self {
            result: Err(message.to_string()),
            failure: Some(failure),
            duration,
            metric: McpCallMetricOutcome::RequestFailure,
            metric_duration: Some(duration),
        }
    }
}
