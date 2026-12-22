//! The private V8 factories consume the same wire spellings as native receipts.
//! Only enum values cross this boundary, never user objects or command output.

use std::sync::LazyLock;

use codex_code_mode_protocol::PatchChangeKind;
use codex_code_mode_protocol::PatchOutcome;
use codex_code_mode_protocol::RetrievalAvailability;
use codex_code_mode_protocol::command_outcome::ExecShutdownStatus;
use codex_code_mode_protocol::command_outcome::ExecutionState;
use codex_protocol::artifact::{
    ContinuationStopReason, FeatureStatus, HistoricalAuthenticity, PathStatus, ReadMode,
    SelectionStatus, ToolOutputSelectorStatus,
};
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;

// Graphs extend Promise.allSettled's vocabulary with dependency skips.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BatchStatus {
    Fulfilled,
    Rejected,
    Skipped,
}

impl BatchStatus {
    pub(super) fn from_value(value: &serde_json::Value) -> Option<Self> {
        // The summary admits strings only, not externally tagged objects.
        value.as_str()?;
        serde::Deserialize::deserialize(value).ok()
    }
}

macro_rules! wire_values {
    ($($name:ident { $($variant:ident),+ }),+ $(,)?) => {
        serde_json::json!({
            $((stringify!($name)): { $((stringify!($variant)): $name::$variant),+ }),+
        })
    };
}

static VALUES: LazyLock<String> = LazyLock::new(|| {
    wire_values!(
        BatchStatus { Fulfilled, Rejected, Skipped },
        ContinuationStopReason { Budget, PageLimit },
        ExecShutdownStatus { ShutdownConfirmed, ShutdownUncertain },
        ExecutionState { Running, Exited, Unknown, NotStarted },
        FeatureStatus { Verified, Regressed, Indeterminate, NotExercised, ExercisedButUnverified },
        HistoricalAuthenticity { Authenticated, Unverified },
        PatchChangeKind { Add, Delete, Update },
        PatchOutcome { Committed, Unchanged, Failed },
        PathStatus { NotFound, Resolved },
        ReadMode { NotFound, UnsupportedText, ByteRanges },
        RetrievalAvailability { Available },
        SelectionStatus { Failed },
        ToolOutputSelectorStatus { Ok, Invalid, SelectorTooLarge, AggregateOmitted },
        StepStatus { Pending, InProgress, Completed },
        ToolDispatchState { NotAdmitted },
        ToolEffectsState { None, Unknown },
        ToolExecutionState { NotStarted, Completed, Unknown },
        ToolFailureCode { Failed, UncertainEffects, TimedOut, StaleInput, InvalidSyntax },
    )
    .to_string()
});

pub(super) fn prepare<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Value>, String> {
    v8::String::new(scope, &VALUES)
        .and_then(|json| v8::json::parse(scope, json))
        .ok_or_else(|| "failed to initialize receipt statuses".to_string())
}
