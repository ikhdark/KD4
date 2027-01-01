//! The private V8 factories consume the same wire spellings as native receipts.
//! Only protocol constants cross this boundary, never user objects or command output.

use std::sync::LazyLock;

use codex_code_mode_protocol::MERGED_WITH_LATER_CHANGE;
use codex_code_mode_protocol::PatchChangeKind;
use codex_code_mode_protocol::PatchOutcome;
use codex_code_mode_protocol::RetrievalAvailability;
use codex_code_mode_protocol::SOURCE_CHANGES_NOTICE;
use codex_code_mode_protocol::command_outcome::{
    ENVIRONMENT_CRASH_PREFIX, ExecObservationReason, ExecShutdownStatus, ExecutionState,
    GroupWaitStatus,
};
use codex_protocol::artifact::{
    ContinuationStopReason, EnclosureStatus, FeatureStatus, FreshnessReason, FreshnessStatus,
    HistoricalAuthenticity, ReadMode, StructuralExtension,
    ToolOutputSelectorStatus,
};
use codex_protocol::plan_tool::StepBlock;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;

// The one batch limit of read_files and of every helper over its rows. Calls queue behind
// a small concurrency, so this bounds bookkeeping, not parallel work.
// Every admitted read_files branch must participate in causal joins.
pub(super) const READ_FILE_PATH_LIMIT: u32 = 256;

// The vocabulary of Promise.allSettled.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BatchStatus {
    Fulfilled,
    Rejected,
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
    let mut values = wire_values!(
        BatchStatus { Fulfilled, Rejected },
        ContinuationStopReason { Budget, PageLimit },
        EnclosureStatus { NotFound },
        ExecObservationReason { NoOutputObserved },
        ExecShutdownStatus { ShutdownConfirmed, ShutdownUncertain },
        ExecutionState { Running, Exited, Unknown, NotStarted },
        FeatureStatus { Verified, Regressed },
        FreshnessReason { RepresentationUnavailable },
        FreshnessStatus { Matches, Changed, Unknown },
        HistoricalAuthenticity { Authenticated, Unverified },
        PatchChangeKind { Add, Delete, Update },
        PatchOutcome { Committed, Unchanged, Failed },
        ReadMode { NotFound, UnsupportedText, ByteRanges },
        RetrievalAvailability { Available },
        ToolOutputSelectorStatus { Ok, Invalid, SelectorTooLarge, AggregateOmitted },
        StepBlock { Blocked },
        StepStatus { Pending, InProgress, Completed },
        ToolDispatchState { NotAdmitted },
        ToolEffectsState { None, Unknown },
        ToolExecutionState { NotStarted, Completed, Unknown },
        ToolFailureCode { Failed, UncertainEffects, TimedOut, StaleInput, InvalidSyntax },
    );
    values["ReadFilePathLimit"] = serde_json::json!(READ_FILE_PATH_LIMIT);
    values["LastReadFact"] = serde_json::json!(super::own_edits::LAST_READ_FACT);
    values["MergedWithLaterChange"] = serde_json::json!(MERGED_WITH_LATER_CHANGE);
    values["SourceChangesNotice"] = serde_json::json!(SOURCE_CHANGES_NOTICE);
    values["GroupWaitStatuses"] = serde_json::json!(GroupWaitStatus::ALL);
    values["StructuralExtensions"] = serde_json::json!(StructuralExtension::ALL);
    values["EnvironmentCrashPrefix"] = serde_json::json!(ENVIRONMENT_CRASH_PREFIX);
    values["VerificationChecks"] = serde_json::json!(codex_code_mode_protocol::VERIFICATION_CHECKS);
    values.to_string()
});

pub(super) fn prepare<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Value>, String> {
    v8::String::new(scope, &VALUES)
        .and_then(|json| v8::json::parse(scope, json))
        .ok_or_else(|| "failed to initialize receipt statuses".to_string())
}
