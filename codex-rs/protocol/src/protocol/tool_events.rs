//! Hook, review, command, patch and MCP payloads.

mod approval_decision;
mod code_review;
mod file_changes;
mod hooks;
mod mcp_servers;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_with::serde_as;
use strum_macros::Display;
use ts_rs::TS;

pub use approval_decision::ReviewDecision;
pub use code_review::ReviewCodeLocation;
pub use code_review::ReviewFinding;
pub use code_review::ReviewLineRange;
pub use code_review::ReviewOutputEvent;
pub use code_review::ReviewTarget;
pub use file_changes::Chunk;
pub use file_changes::FileChange;
pub use file_changes::PatchApplyStatus;
pub use file_changes::PatchApplyUpdatedEvent;
pub use file_changes::TurnDiffEvent;
pub use hooks::HookCompletedEvent;
pub use hooks::HookEventName;
pub use hooks::HookExecutionMode;
pub use hooks::HookHandlerType;
pub use hooks::HookOutputEntry;
pub use hooks::HookOutputEntryKind;
pub use hooks::HookRunStatus;
pub use hooks::HookRunSummary;
pub use hooks::HookScope;
pub use hooks::HookSource;
pub use hooks::HookStartedEvent;
pub use hooks::HookTrustStatus;
pub use mcp_servers::McpInvocation;
pub use mcp_servers::McpStartupCompleteEvent;
pub use mcp_servers::McpStartupFailure;
pub use mcp_servers::McpStartupStatus;
pub use mcp_servers::McpStartupUpdateEvent;
pub use mcp_servers::McpToolCallProgressEvent;
pub use mcp_servers::new_mcp_startup_attempt_id;

#[derive(
    Debug, Clone, Copy, Display, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecCommandSource {
    #[default]
    Agent,
    UserShell,
    UnifiedExecStartup,
    UnifiedExecInteraction,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ExecCommandStatus {
    Completed,
    Failed,
    Declined,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
}

#[serde_as]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
pub struct ExecCommandOutputDeltaEvent {
    /// Identifier for the ExecCommandBegin that produced this chunk.
    pub call_id: String,
    /// Which stream produced this chunk.
    pub stream: ExecOutputStream,
    /// Raw bytes from the stream (may not be valid UTF-8).
    #[serde_as(as = "serde_with::base64::Base64")]
    #[schemars(with = "String")]
    #[ts(type = "string")]
    pub chunk: Vec<u8>,
}

#[serde_as]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
pub struct TerminalInteractionEvent {
    /// Identifier for the ExecCommandBegin that produced this chunk.
    pub call_id: String,
    /// Process id associated with the running command.
    pub process_id: String,
    /// Stdin sent to the running session.
    pub stdin: String,
}
