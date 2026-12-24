use codex_protocol::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::CellId;
use crate::CellState;
use crate::CodeModeToolKind;
use crate::FunctionCallOutputContentItem;
use crate::ToolDefinition;

pub const DEFAULT_EXEC_YIELD_TIME_MS: u64 = 10_000;
/// Reserved internal wait value that asks the runtime to wake only when a cell
/// produces output or reaches a terminal state. Model-facing schemas cap
/// ordinary yield intervals far below this value.
pub const OWNER_HELD_STATE_CHANGE_YIELD_TIME_MS: u64 = u64::MAX;
/// Reserved owner wait that buffers output until explicit yield or completion.
/// The caller owns interruption; the cell actor yields after ten idle minutes
/// without output or a nested-call completion, without terminating the cell.
pub const OWNER_HELD_DECISION_YIELD_TIME_MS: u64 = u64::MAX - 1;
/// Default coherent evidence-packet budget when no per-call limit is requested.
pub const DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL: usize = 10_000;
/// Maximum coherent evidence-packet budget accepted from an explicit request.
/// Above the default so one round trip can carry known-bulk evidence instead
/// of paging it across model turns; a configured `tool_output_token_limit`
/// still lowers the effective ceiling.
pub const MAX_OUTPUT_TOKENS_PER_EXEC_CALL: usize = 40_000;
/// Fallback nested display budget when no owning cell budget is available.
/// Runtime dispatch scales this reserve with the owning cell's budget, not its buffered bytes.
pub const MAX_NESTED_COMMAND_OUTPUT_TOKENS: usize = DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL * 4 / 5;
/// Hard deadline applied to a single nested tool call when the host supplies no
/// per-cell default. A host-supplied default must still leave room for the
/// longest wait its own tools can be asked to perform.
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;
/// Ceiling for both the per-cell default and an explicit per-call
/// `{timeout_ms}` override.
pub const MAX_TOOL_TIMEOUT_MS: u64 = 30 * 60 * 1_000;

/// Leave dispatch/transport time around a deadline owned by the invoked tool.
pub const NESTED_TOOL_TIMEOUT_GRACE_MS: u64 = 15_000;

/// A sibling command can hold the workspace through its full silence
/// window. Budget for its handback, not the potentially much longer poll.
pub const WORKSPACE_HANDOFF_MS: u64 =
    crate::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS + NESTED_TOOL_TIMEOUT_GRACE_MS;

pub fn workspace_read_admission_ms(native_name: &str) -> Option<u64> {
    matches!(native_name, "read_file" | "list_files").then_some(WORKSPACE_HANDOFF_MS)
}

pub fn tool_owned_timeout_with_grace(timeout_ms: u64) -> u64 {
    let extended = timeout_ms.saturating_add(NESTED_TOOL_TIMEOUT_GRACE_MS);
    if extended > MAX_TOOL_TIMEOUT_MS {
        // The tool still enforces its deadline. Do not substitute an earlier
        // wrapper cutoff when its wait exceeds the explicit wrapper option cap.
        0
    } else {
        extended.max(DEFAULT_TOOL_TIMEOUT_MS)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecuteRequest {
    /// Host-selected, thread-scoped named-value snapshot. Never a script-selected path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_path: Option<std::path::PathBuf>,
    pub tool_call_id: String,
    pub enabled_tools: std::sync::Arc<[ToolDefinition]>,
    pub source: String,
    pub yield_time_ms: Option<u64>,
    pub max_output_tokens: Option<usize>,
    /// Per-cell hard deadline for a nested tool call that does not pass an
    /// explicit `{timeout_ms}`. Absent falls back to `DEFAULT_TOOL_TIMEOUT_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WaitRequest {
    pub cell_id: CellId,
    pub yield_time_ms: u64,
    /// Host-selected recovery of an already opted-in thread snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ReceiptRecovery>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptRecovery {
    pub path: std::path::PathBuf,
    /// Stale generations may recover receipts, never observe or cancel actors.
    #[serde(default)]
    pub terminal_only: bool,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub enum WaitOutcome {
    LiveCell(RuntimeResponse),
    MissingCell(RuntimeResponse),
}

impl From<WaitOutcome> for RuntimeResponse {
    /// Discards cell existence information at the response presentation boundary.
    /// Perform existence-sensitive bookkeeping or recovery before converting.
    fn from(outcome: WaitOutcome) -> Self {
        match outcome {
            WaitOutcome::LiveCell(response) | WaitOutcome::MissingCell(response) => response,
        }
    }
}

/// Output rejected by runtime admission is discarded, not retained for recovery.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct OutputLoss {
    pub discarded_items: u64,
    /// A lower bound because full buffers may reject values before conversion.
    pub discarded_bytes_lower_bound: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum RuntimeResponse {
    Yielded {
        cell_id: CellId,
        content_items: Vec<FunctionCallOutputContentItem>,
    },
    ExplicitYield {
        cell_id: CellId,
        content_items: Vec<FunctionCallOutputContentItem>,
    },
    Terminated {
        cell_id: CellId,
        content_items: Vec<FunctionCallOutputContentItem>,
    },
    Result {
        cell_id: CellId,
        content_items: Vec<FunctionCallOutputContentItem>,
        error_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_loss: Option<OutputLoss>,
    },
}

impl RuntimeResponse {
    /// Classify the raw response. An observation failure is not evidence
    /// of the underlying cell's state; observers handle that separately.
    pub fn state(&self) -> CellState {
        match self {
            Self::Yielded { .. } => CellState::InProgress,
            Self::ExplicitYield { .. } => CellState::Yielded,
            Self::Terminated { .. } => CellState::Terminated,
            Self::Result { error_text: Some(_), .. } => CellState::Failed,
            Self::Result { error_text: None, .. } => CellState::Completed,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.state().is_terminal()
    }

    fn parts(&self) -> (&CellId, &[FunctionCallOutputContentItem]) {
        match self {
            Self::Yielded { cell_id, content_items }
            | Self::ExplicitYield { cell_id, content_items }
            | Self::Terminated { cell_id, content_items }
            | Self::Result { cell_id, content_items, .. } => (cell_id, content_items),
        }
    }

    fn parts_mut(&mut self) -> (&mut CellId, &mut Vec<FunctionCallOutputContentItem>) {
        match self {
            Self::Yielded { cell_id, content_items }
            | Self::ExplicitYield { cell_id, content_items }
            | Self::Terminated { cell_id, content_items }
            | Self::Result { cell_id, content_items, .. } => (cell_id, content_items),
        }
    }

    pub fn cell_id(&self) -> &CellId {
        self.parts().0
    }

    pub fn cell_id_mut(&mut self) -> &mut CellId {
        self.parts_mut().0
    }

    pub fn content_items(&self) -> &[FunctionCallOutputContentItem] {
        self.parts().1
    }

    pub fn content_items_mut(&mut self) -> &mut Vec<FunctionCallOutputContentItem> {
        self.parts_mut().1
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CodeModeNestedToolCall {
    pub cell_id: CellId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub runtime_tool_call_id: String,
    /// Runtime-owned causal result inputs; None is unobserved/unsupported flow.
    /// Empty certifies a root fork, not a guessed absence of dependencies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_predecessors: Option<Vec<String>>,
    /// Encoded output already buffered in the cell at dispatch. Nested display
    /// projection is independent of this observation; final packet fitting charges printed output.
    #[serde(default)]
    pub buffered_output_bytes: usize,
    pub tool_name: ToolName,
    pub tool_kind: CodeModeToolKind,
    /// Missing input is distinct from an explicitly supplied JSON null.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_input"
    )]
    pub input: Option<JsonValue>,
    /// Instant at which the runtime's wrapper timeout fires for this call,
    /// expressed on the receiving process's own clock.
    ///
    /// Every stage before observation is charged against it, so a handler that
    /// can wait should complete cooperatively before it rather than be
    /// cancelled at it. Not serialized: an `Instant` is process local, so the
    /// out-of-process wire form carries a shared-monotonic reading instead and
    /// the receiver converts once, at receipt, into this field.
    #[serde(skip)]
    pub nested_deadline: Option<std::time::Instant>,
}

pub(crate) fn deserialize_present_input<'de, D>(
    deserializer: D,
) -> Result<Option<JsonValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    JsonValue::deserialize(deserializer).map(Some)
}
