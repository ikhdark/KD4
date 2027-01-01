//! Owns the description of one tool available to a cell.

use codex_protocol::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeModeToolKind {
    Function,
    Freeform,
}

impl CodeModeToolKind {
    pub(super) fn input_name(self) -> &'static str {
        match self {
            Self::Function => "args",
            Self::Freeform => "input",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub tool_name: ToolName,
    /// Immutable rendered contract, shared by per-cell timeout overlays.
    pub description: std::sync::Arc<str>,
    /// Explicit producer-owned shared guidance, never inferred from prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_description: Option<std::sync::Arc<str>>,
    pub kind: CodeModeToolKind,
    pub input_schema: Option<JsonValue>,
    pub output_schema: Option<JsonValue>,
    /// Default for this tool only; an explicit per-call timeout takes precedence.
    /// Zero delegates deadline ownership to the tool (host policy only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_timeout_ms: Option<u64>,
}

impl ToolDefinition {
    /// Private post-render annotation carried inside the schema
    /// slot. Its value is the exact plain name attested by the registry.
    pub const NATIVE_OWNER_KEY: &'static str = "x-codex-native-owner-v1";

    /// Pre-render annotation of a native group's input schema: the result schema of
    /// each operation, every one its own reference root. Rendering removes it.
    pub const OPERATION_RESULTS_KEY: &'static str = "x-codex-operation-results-v1";
}

pub fn is_code_mode_nested_tool(tool_name: &str) -> bool {
    tool_name != crate::PUBLIC_TOOL_NAME && tool_name != crate::WAIT_TOOL_NAME
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnabledToolMetadata {
    pub tool_name: ToolName,
    pub global_name: String,
    pub default_timeout_ms: Option<u64>,
    pub description: std::sync::Arc<str>,
    pub kind: CodeModeToolKind,
}
