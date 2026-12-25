//! Cell ID, execute and wait request payloads.

mod nested_call;
mod runtime_response;

use std::num::TryFromIntError;

use serde::Deserialize;
use serde::Serialize;

use super::WireToolCatalog;
use super::WireToolDefinitions;
use crate::CellId;
use crate::ExecuteRequest;
use crate::WaitRequest;
pub use nested_call::WireNestedParentJoin;
pub use nested_call::WireNestedToolCall;
pub use runtime_response::WireContentItem;
pub use runtime_response::WireImageDetail;
pub use runtime_response::WireRuntimeResponse;
pub use runtime_response::WireWaitOutcome;

/// A cell identifier with a wire representation owned by protocol V1.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct WireCellId(String);

impl WireCellId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<CellId> for WireCellId {
    fn from(value: CellId) -> Self {
        Self(value.as_str().to_string())
    }
}

impl From<&CellId> for WireCellId {
    fn from(value: &CellId) -> Self {
        Self(value.as_str().to_string())
    }
}

impl From<WireCellId> for CellId {
    fn from(value: WireCellId) -> Self {
        Self::new(value.0)
    }
}

/// The complete execute request shape supported by protocol V1.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireExecuteRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<WireToolCatalog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_path: Option<std::path::PathBuf>,
    pub tool_call_id: String,
    pub enabled_tools: WireToolDefinitions,
    pub source: String,
    pub yield_time_ms: Option<u64>,
    pub max_output_tokens: Option<i32>,
    /// Absent on peers that predate the per-cell nested-tool deadline; the
    /// runtime then falls back to `DEFAULT_TOOL_TIMEOUT_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool_timeout_ms: Option<u64>,
}

impl TryFrom<ExecuteRequest> for WireExecuteRequest {
    type Error = TryFromIntError;

    fn try_from(value: ExecuteRequest) -> Result<Self, Self::Error> {
        let max_output_tokens = value.max_output_tokens.map(i32::try_from).transpose()?;
        Ok(Self {
            catalog: None,
            state_path: value.state_path,
            tool_call_id: value.tool_call_id,
            enabled_tools: WireToolDefinitions::Shared(value.enabled_tools),
            source: value.source,
            yield_time_ms: value.yield_time_ms,
            max_output_tokens,
            default_tool_timeout_ms: value.default_tool_timeout_ms,
        })
    }
}

impl TryFrom<WireExecuteRequest> for ExecuteRequest {
    type Error = TryFromIntError;

    fn try_from(value: WireExecuteRequest) -> Result<Self, Self::Error> {
        let max_output_tokens = value.max_output_tokens.map(usize::try_from).transpose()?;
        Ok(Self {
            state_path: value.state_path,
            tool_call_id: value.tool_call_id,
            enabled_tools: value.enabled_tools.into_runtime(),
            source: value.source,
            yield_time_ms: value.yield_time_ms,
            max_output_tokens,
            default_tool_timeout_ms: value.default_tool_timeout_ms,
        })
    }
}

/// The complete wait request shape supported by protocol V1.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireWaitRequest {
    pub cell_id: WireCellId,
    pub yield_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<crate::ReceiptRecovery>,
}

impl From<WaitRequest> for WireWaitRequest {
    fn from(value: WaitRequest) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            yield_time_ms: value.yield_time_ms,
            recovery: value.recovery,
        }
    }
}

impl From<WireWaitRequest> for WaitRequest {
    fn from(value: WireWaitRequest) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            yield_time_ms: value.yield_time_ms,
            recovery: value.recovery,
        }
    }
}
