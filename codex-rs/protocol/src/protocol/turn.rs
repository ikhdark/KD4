//! Turn lifecycle, final answer and completion assessment.

mod completion_assessment;
mod final_answer;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::timing::profile::TurnTiming;

use super::ErrorEvent;
pub use completion_assessment::TurnCompletionAssessment;
pub use completion_assessment::TurnTaskDisposition;
pub use completion_assessment::TurnValidationUncertainty;
pub use final_answer::AcceptedFinalMessage;
pub use final_answer::AcceptedFinalMessageOrigin;
pub use final_answer::TurnFinalAnswer;
pub use final_answer::TurnFinalRenderAck;
pub use final_answer::TurnFinalTail;
pub use final_answer::TurnRequiredEvidenceFrontier;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum TurnExecutionStopCause {
    SubagentContextBudget,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum HarnessPhase {
    ResourceResolution,
    DiffTracker,
    WorkspaceGate,
    EvidenceTracker,
    Delivery,
    ProcessCleanup,
    ReadyToSample,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnPhaseChangedEvent {
    pub turn_id: String,
    pub phases: Vec<HarnessPhase>,
}

/// Authoritative typed tool result surfaced as the terminal result of a turn.
/// `canonicalMessage`, when present, is owner-authored and may be copied
/// unchanged into legacy last-message consumers. `value` is never rendered into
/// synthetic assistant prose by the host.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SurfacedToolResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_call_id: Option<String>,
    pub adapter: String,
    pub value: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub canonical_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnCompleteEvent {
    pub turn_id: String,
    pub last_agent_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub surfaced_result: Option<SurfacedToolResult>,
    /// Terminal error details when the turn completed unsuccessfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<ErrorEvent>,
    /// Unix timestamp (in seconds) when the turn completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub completed_at: Option<i64>,
    /// Duration from turn start to the frozen core terminal boundary, if known.
    /// Detail export/event enqueue after that boundary are excluded; not client delivery latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub duration_ms: Option<i64>,
    /// Duration until the turn consumer observes nonempty model content (text,
    /// exposed reasoning, or tool input), excluding internal compaction. This is
    /// not provider-internal token timing. Timing schemas <=32 measured first
    /// visible output instead; older records must retain that interpretation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub time_to_first_token_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timing: Option<Box<TurnTiming>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnStartedEvent {
    pub turn_id: String,
    // Persist for rollout consumers that correlate turns with telemetry traces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub trace_id: Option<String>,
    /// Unix timestamp (in seconds) when the turn started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub started_at: Option<i64>,
    // TODO(aibrahim): make this not optional
    pub model_context_window: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnAbortedEvent {
    pub turn_id: Option<String>,
    pub reason: TurnAbortReason,
    /// Unix timestamp (in seconds) when the turn was aborted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub completed_at: Option<i64>,
    /// Duration between turn start and abort in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timing: Option<Box<TurnTiming>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum TurnAbortReason {
    Interrupted,
    Replaced,
    ReviewEnded,
    BudgetLimited,
    InternalError,
    /// Recovery found an open turn after its owning process disappeared.
    ProcessLost,
    /// The session shut down (application exit, thread unload, or delegate
    /// teardown) while the turn was running; the user did not interrupt it.
    SessionShutdown,
}
