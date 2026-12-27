//! The private V8 factories consume the same wire spellings as native receipts.
//! Only protocol constants cross this boundary, never user objects or command output.

use std::sync::LazyLock;

use codex_code_mode_protocol::EVIDENCE_SEQUENCE_COLUMNS;
use codex_code_mode_protocol::EVIDENCE_SEQUENCE_MAX_ROWS;
use codex_code_mode_protocol::EVIDENCE_SEQUENCE_VALUES;
use codex_code_mode_protocol::PatchChangeKind;
use codex_code_mode_protocol::PatchOutcome;
use codex_code_mode_protocol::RetrievalAvailability;
use codex_code_mode_protocol::SOURCE_CHANGES_NOTICE;
use codex_code_mode_protocol::command_outcome::{
    DependencyCoverage, ENVIRONMENT_CRASH_PREFIX, ExecObservationReason, ExecShutdownStatus, ExecutionState, GroupWaitMode,
    GroupWaitStatus, NESTED_POLL_MARGIN, OUTPUT_FINALIZATION_RESERVE, ValidationReceiptStatus,
};
use codex_protocol::artifact::{
    ContinuationStopReason, EnclosureStatus, FeatureStatus, FreshnessReason, FreshnessStatus,
    HistoricalAuthenticity, PathStatus, ReadMode, SelectionStatus, StructuralExtension,
    ToolOutputSelectorStatus,
};
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;

// The one batch limit of read_files and of every helper over its rows. Calls queue behind
// a small concurrency, so this bounds bookkeeping, not parallel work.
// Every admitted read_files branch must participate in graph acceptance and causal joins.
pub(super) const READ_FILE_PATH_LIMIT: u32 = 256;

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
    let mut values = wire_values!(
        BatchStatus { Fulfilled, Rejected, Skipped },
        ContinuationStopReason { Budget, PageLimit },
        DependencyCoverage { Complete },
        EnclosureStatus { NotFound },
        ExecObservationReason { NoOutputObserved },
        ExecShutdownStatus { ShutdownConfirmed, ShutdownUncertain },
        ExecutionState { Running, Exited, Unknown, NotStarted },
        FeatureStatus { Verified, Regressed, Indeterminate, NotExercised, ExercisedButUnverified },
        FreshnessReason { RepresentationUnavailable },
        FreshnessStatus { Matches, Changed, Unknown },
        GroupWaitMode { Any, All },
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
        ValidationReceiptStatus { Reused },
    );
    values["ReadFilePathLimit"] = serde_json::json!(READ_FILE_PATH_LIMIT);
    values["SourceChangesNotice"] = serde_json::json!(SOURCE_CHANGES_NOTICE);
    values["GroupWaitStatuses"] = serde_json::json!(GroupWaitStatus::ALL);
    values["StructuralExtensions"] = serde_json::json!(StructuralExtension::ALL);
    values["EnvironmentCrashPrefix"] = serde_json::json!(ENVIRONMENT_CRASH_PREFIX);
    values["VerificationChecks"] = serde_json::json!(codex_code_mode_protocol::VERIFICATION_CHECKS);
    values["CommandReturnMarginMs"] =
        serde_json::json!((OUTPUT_FINALIZATION_RESERVE + NESTED_POLL_MARGIN).as_millis());
    values["EvidenceSequenceLimits"] = serde_json::json!({
        "MinValues": EVIDENCE_SEQUENCE_VALUES.start(),
        "MaxValues": EVIDENCE_SEQUENCE_VALUES.end(),
        "MinColumns": EVIDENCE_SEQUENCE_COLUMNS.start(),
        "MaxColumns": EVIDENCE_SEQUENCE_COLUMNS.end(),
        "MaxRows": EVIDENCE_SEQUENCE_MAX_ROWS,
    });
    values.to_string()
});

pub(super) fn prepare<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Result<v8::Local<'s, v8::Value>, String> {
    v8::String::new(scope, &VALUES)
        .and_then(|json| v8::json::parse(scope, json))
        .ok_or_else(|| "failed to initialize receipt statuses".to_string())
}
