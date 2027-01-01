//! Thread item lifecycle and delta notifications.

use super::FileUpdateChange;
use super::ThreadItem;
use codex_protocol::models::ResponseItem;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_with::serde_as;
use ts_rs::TS;
pub use crate::protocol::v2::item::approvals::CommandExecutionApprovalDecision;
pub use crate::protocol::v2::item::approvals::CommandExecutionRequestApprovalParams;
pub use crate::protocol::v2::item::approvals::CommandExecutionRequestApprovalResponse;
pub use crate::protocol::v2::item::approvals::FileChangeApprovalDecision;
pub use crate::protocol::v2::item::approvals::FileChangeRequestApprovalParams;
pub use crate::protocol::v2::item::approvals::FileChangeRequestApprovalResponse;
pub use crate::protocol::v2::item::dynamic_tool_call::DynamicToolCallParams;
pub use crate::protocol::v2::item::dynamic_tool_call::DynamicToolCallResponse;
pub use crate::protocol::v2::item::user_input_request::ToolRequestUserInputAnswer;
pub use crate::protocol::v2::item::user_input_request::ToolRequestUserInputOption;
pub use crate::protocol::v2::item::user_input_request::ToolRequestUserInputParams;
pub use crate::protocol::v2::item::user_input_request::ToolRequestUserInputQuestion;
pub use crate::protocol::v2::item::user_input_request::ToolRequestUserInputResponse;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ItemStartedNotification {
    pub item: ThreadItem,
    pub thread_id: String,
    pub turn_id: String,
    /// Unix timestamp (in milliseconds) when this item lifecycle started.
    #[ts(type = "number")]
    pub started_at_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ItemCompletedNotification {
    /// MCP calls in this event have reached a terminal status.
    #[schemars(schema_with = "completed_item_schema")]
    pub item: ThreadItem,
    pub thread_id: String,
    pub turn_id: String,
    /// Unix timestamp (in milliseconds) when this item lifecycle completed.
    #[ts(type = "number")]
    pub completed_at_ms: i64,
}

fn completed_item_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    crate::protocol::serde_helpers::schema_excluding_fields::<ThreadItem>(
        generator,
        [
            ("type", "mcpToolCall".into()),
            ("status", serde_json::json!(super::McpToolCallStatus::InProgress)),
        ],
    )
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct RawResponseItemCompletedNotification {
    pub thread_id: String,
    pub turn_id: String,
    #[schemars(with = "crate::protocol::v2::InjectedResponseItem")]
    #[ts(as = "crate::protocol::v2::InjectedResponseItem")]
    pub item: ResponseItem,
}

// Item-specific progress notifications
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AgentMessageDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
    /// Optional live-emission journal identity, not a client receipt or clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_occurrence: Option<String>,
    /// Active-prefix replay is not newly generated output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
}

// The v2 wire contract exposes indexes as JavaScript numbers.
const MAX_REASONING_PART_INDEX: i64 = crate::rpc::MAX_JAVASCRIPT_SAFE_INTEGER;

pub fn is_valid_reasoning_part_index(index: i64) -> bool {
    (0..=MAX_REASONING_PART_INDEX).contains(&index)
}

fn deserialize_reasoning_part_index<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let index = i64::deserialize(deserializer)?;
    if !is_valid_reasoning_part_index(index) {
        return Err(serde::de::Error::custom(
            "reasoning part index must be a nonnegative JavaScript-safe integer",
        ));
    }
    Ok(index)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ReasoningSummaryTextDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
    #[serde(deserialize_with = "deserialize_reasoning_part_index")]
    #[schemars(range(min = 0, max = "MAX_REASONING_PART_INDEX"))]
    #[ts(type = "number")]
    pub summary_index: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ReasoningSummaryPartAddedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    #[serde(deserialize_with = "deserialize_reasoning_part_index")]
    #[schemars(range(min = 0, max = "MAX_REASONING_PART_INDEX"))]
    #[ts(type = "number")]
    pub summary_index: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ReasoningTextDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
    #[serde(deserialize_with = "deserialize_reasoning_part_index")]
    #[schemars(range(min = 0, max = "MAX_REASONING_PART_INDEX"))]
    #[ts(type = "number")]
    pub content_index: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TerminalInteractionNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub process_id: String,
    pub stdin: String,
}

/// Best-effort display only. Neither delivery nor absence of known gaps
/// establishes complete capture of underlying process output.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandOutputDisplay {
    /// Opaque ID of this command start on this listener, not a process handle.
    pub incarnation: String,
    /// Zero-based UTF-8 byte offset in this stream's decoded listener output,
    /// before transport previews. Not a raw output cursor.
    pub sequence: u32,
    /// True only for the tail offered to a newly attached observer.
    pub replayed: bool,
    /// A known break in display continuity before or within this delta.
    pub gap: bool,
    /// The replay budget omitted earlier text from this stream.
    pub truncated: bool,
}
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecutionOutputDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
    /// Origin of this delta.
    pub stream: codex_protocol::protocol::ExecOutputStream,
    /// Whether invalid UTF-8 was replaced while decoding this delta.
    pub decoding_lossy: bool,
    /// Absent on legacy or unscoped events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub display: Option<CommandOutputDisplay>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FileChangePatchUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// In-progress snapshot for this item, not a delta. Replace the previous
    /// preview for the same thread, turn and item rather than appending it.
    /// Final file changes arrive with the file-change item lifecycle.
    pub changes: Vec<FileUpdateChange>,
}
