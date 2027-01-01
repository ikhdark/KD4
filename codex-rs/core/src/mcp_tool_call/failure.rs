//! Owns what a failed MCP call reports about effects.

use std::time::Duration;

use codex_protocol::mcp::CallToolResult;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::telemetry::McpCallMetricOutcome;

const CANCELLED_AFTER_DISPATCH: &str =
    "MCP tool call cancellation requested; remote completion status is unknown";
const CANCELLED_BEFORE_DISPATCH: &str =
    "MCP tool call aborted by user before dispatch; the remote tool was not invoked";
const NOT_DISPATCHED: &str = "MCP tools/call was not dispatched.";
const DISPATCH_ATTEMPTED: &str =
    "MCP dispatch was attempted; remote completion and effects are unknown.";
const RESPONSE_RECEIVED: &str = "MCP responded, but the failure does not establish remote effects.";
const RECONCILE_BEFORE_RETRY: &str =
    "Check the originating MCP operation and reconcile external state before retrying. Do not automatically replay it.";

/// A script sees only the error. The whole answer stays with the call's result.
const MAX_REASON_BYTES: usize = 2_000;

/// The server's own error text, or KD4's refusal.
pub(super) fn failure_reason(result: &Result<CallToolResult, String>) -> Option<String> {
    let text = match result {
        Err(message) => message.trim().to_owned(),
        Ok(result) => result.content.iter().filter_map(|part| part["text"].as_str())
            .map(str::trim).collect::<Vec<_>>().join("\n"),
    };
    (!text.is_empty()).then(|| codex_utils_string::truncate_middle_chars(&text, MAX_REASON_BYTES))
}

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
    CatalogRefreshing,
    CatalogRefreshFailed,
    ToolNotOffered,
    ServerUnavailable,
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
            | Self::CatalogRefreshing
            | Self::CatalogRefreshFailed
            | Self::ToolNotOffered
            | Self::ServerUnavailable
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
                CANCELLED_AFTER_DISPATCH,
                Self::new(ToolFailureCode::Cancelled, McpFailurePhase::CancelledAfterDispatchAttempt),
            )
        } else {
            (
                CANCELLED_BEFORE_DISPATCH,
                Self::new(ToolFailureCode::Cancelled, McpFailurePhase::CancelledBeforeDispatch),
            )
        }
    }

    pub(super) fn into_tool_failure(
        self, owner_call_id: &str, server: &str, tool: &str, reason: Option<&str>,
    ) -> ToolFailure {
        let dispatch = self.phase.dispatch();
        let mut failure = match dispatch {
            McpFailureState::NotAdmitted => {
                let mut failure = ToolFailure::no_effects(self.code, NOT_DISPATCHED);
                failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
                failure
            }
            McpFailureState::DispatchAttempted => ToolFailure::new(
                self.code,
                DISPATCH_ATTEMPTED,
            ),
            McpFailureState::ResponseReceived => ToolFailure::new(
                self.code,
                RESPONSE_RECEIVED,
            )
            .with_completed_execution(),
        };
        // Some refusals already say that nothing was sent.
        if let Some(reason) = reason.filter(|reason| *reason != failure.message) {
            failure.message = format!("{reason}\n{}", failure.message);
        }
        if failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown {
            failure.safe_next_actions = vec![
                RECONCILE_BEFORE_RETRY.into(),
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
            // A stale or unknown catalog is not an MCP request failure.
            metric: match failure.phase {
                McpFailurePhase::CatalogContractChanged
                | McpFailurePhase::CatalogRefreshing
                | McpFailurePhase::CatalogRefreshFailed
                | McpFailurePhase::ToolNotOffered
                | McpFailurePhase::ServerUnavailable => McpCallMetricOutcome::StaleCatalog,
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
