//! Thread item representations and their corresponding streaming notifications.

mod approvals;
mod collab_agent;
mod command_execution;
mod dynamic_tool_call;
mod file_change;
pub(super) mod messages;
mod user_input_request;

pub use messages::*;

use super::McpToolCallError;
use super::McpToolCallResult;
use super::UserInput;
use super::base64_schema::ExactOutputBase64;
pub use codex_extension_items::image_generation::ImageGenerationItem;
pub use codex_extension_items::web_search::WebSearchAction;
pub use codex_extension_items::web_search::WebSearchItem;
pub use codex_protocol::items::ContextCompactionSource;
pub use codex_protocol::items::ContextCompactionStatus;
use codex_protocol::models::MessagePhase;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_path_uri::LegacyAppPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use ts_rs::TS;
pub use collab_agent::CollabAgentState;
pub use collab_agent::CollabAgentStatus;
pub use collab_agent::CollabAgentTool;
pub use collab_agent::CollabAgentToolCallStatus;
pub use collab_agent::SubAgentActivityKind;
pub use command_execution::CommandAction;
pub use command_execution::CommandExecutionSource;
pub use command_execution::CommandExecutionStatus;
pub use crate::protocol::v2::mcp::tool_call::McpToolCallAppContext;
pub use crate::protocol::v2::mcp::tool_call::McpToolCallStatus;
pub use dynamic_tool_call::DynamicToolCallOutputContentItem;
pub use dynamic_tool_call::DynamicToolCallStatus;
pub use file_change::FileUpdateChange;
pub use file_change::PatchApplyStatus;
pub use file_change::PatchChangeKind;

// Historical messages from older peers can include retired selections.
// Keep this compatibility confined to returned items, never submitted input.
fn deserialize_message_content<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<UserInput>, D::Error> {
    let mut content = JsonValue::deserialize(deserializer)?;
    codex_protocol::user_input::discard_retired_selections(Some(&mut content));
    serde_json::from_value(content).map_err(serde::de::Error::custom)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum ThreadItem {
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    UserMessage {
        id: String,
        client_id: Option<String>,
        /// True for a receipted turn start, false for a steer, absent for legacy input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        is_turn_start: Option<bool>,
        #[serde(deserialize_with = "deserialize_message_content")]
        content: Vec<UserInput>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    HookPrompt {
        id: String,
        fragments: Vec<HookPromptFragment>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    AgentMessage {
        id: String,
        text: String,
        #[serde(default)]
        phase: Option<MessagePhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        interruption: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    /// A historical tool item whose payload was intentionally omitted.
    OmittedTool {
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<String>,
        #[serde(default)]
        content: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    CommandExecution {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        output_metadata: Option<codex_protocol::items::CommandExecutionOutputMetadata>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        stdout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        stderr: Option<String>,
        /// The command to be executed.
        command: String,
        /// The command's working directory.
        cwd: LegacyAppPathString,
        /// Identifier for the underlying PTY process (when available).
        process_id: Option<String>,
        /// Model-visible exec call that owns a nested code-mode command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        parent_call_id: Option<String>,
        /// Stable code-mode cell that issued the nested command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        parent_cell_id: Option<String>,
        /// Runtime invocation id within the owning code-mode cell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        runtime_tool_call_id: Option<String>,
        /// Unique dispatch execution id used by timing and lifecycle records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        execution_id: Option<String>,
        #[serde(default)]
        source: CommandExecutionSource,
        status: CommandExecutionStatus,
        /// A best-effort parsing of the command to understand the action(s) it will perform.
        /// This returns a list of CommandAction objects because a single shell command may
        /// be composed of many commands piped together.
        command_actions: Vec<CommandAction>,
        /// The command's output, aggregated from stdout and stderr.
        aggregated_output: Option<String>,
        /// The command's exit code.
        exit_code: Option<i32>,
        /// The duration of the command execution in milliseconds.
        #[schemars(range(min = 0))]
        #[ts(type = "number | null")]
        duration_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    FileChange {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        effects: Option<codex_protocol::items::FileChangeEffects>,
        changes: Vec<FileUpdateChange>,
        status: PatchApplyStatus,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    McpToolCall {
        id: String,
        server: String,
        tool: String,
        status: McpToolCallStatus,
        arguments: JsonValue,
        app_context: Option<McpToolCallAppContext>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        /// Prefer `appContext.resourceUri` when app context is available.
        /// This field remains supported for calls without a connector identity.
        mcp_app_resource_uri: Option<String>,
        plugin_id: Option<String>,
        result: Option<Box<McpToolCallResult>>,
        error: Option<McpToolCallError>,
        /// The duration of the MCP tool call in milliseconds.
        #[schemars(range(min = 0))]
        #[ts(type = "number | null")]
        duration_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    DynamicToolCall {
        id: String,
        namespace: Option<String>,
        tool: String,
        arguments: JsonValue,
        status: DynamicToolCallStatus,
        content_items: Option<Vec<DynamicToolCallOutputContentItem>>,
        success: Option<bool>,
        error: Option<String>,
        /// The duration of the dynamic tool call in milliseconds.
        #[schemars(range(min = 0))]
        #[ts(type = "number | null")]
        duration_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    CollabAgentToolCall {
        /// Unique identifier for this collab tool call.
        id: String,
        /// Name of the collab tool that was invoked.
        tool: CollabAgentTool,
        /// Current status of the collab tool call.
        status: CollabAgentToolCallStatus,
        /// Thread ID of the agent issuing the collab request.
        sender_thread_id: String,
        /// Thread ID of the receiving agent, when applicable. In case of spawn operation,
        /// this corresponds to the newly spawned agent.
        receiver_thread_ids: Vec<String>,
        /// Prompt text sent as part of the collab tool call, when available.
        prompt: Option<String>,
        /// Model requested for the spawned agent, when applicable.
        model: Option<String>,
        /// Reasoning effort requested for the spawned agent, when applicable.
        reasoning_effort: Option<ReasoningEffort>,
        /// Last known status of the target agents, when available.
        agents_states: HashMap<String, CollabAgentState>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    SubAgentActivity {
        id: String,
        kind: SubAgentActivityKind,
        agent_thread_id: String,
        agent_path: String,
    },
    WebSearch(WebSearchItem),
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ImageView {
        id: String,
        path: LegacyAppPathString,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Sleep {
        id: String,
        #[ts(type = "number")]
        duration_ms: u64,
    },
    #[schemars(schema_with = "image_generation_item_schema")]
    ImageGeneration(ImageGenerationItem),
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    EnteredReviewMode {
        id: String,
        review: String,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ExitedReviewMode {
        id: String,
        review: String,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ContextCompaction {
        id: String,
        status: ContextCompactionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        source: Option<ContextCompactionSource>,
        /// Active context tokens before the replacement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 0))]
        #[ts(optional, type = "number")]
        tokens_before: Option<i64>,
        /// Active context tokens after the replacement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 0))]
        #[ts(optional, type = "number")]
        tokens_after: Option<i64>,
        /// Images dropped from the retained task input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        omitted_image_count: Option<usize>,
        /// Images kept in the retained task input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        retained_image_count: Option<usize>,
        /// Whether earlier text was dropped rather than summarized in place.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        omitted_text: Option<bool>,
    },
}

fn image_generation_item_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    use schemars::schema::Schema;

    let mut schema = ImageGenerationItem::json_schema(generator).into_object();
    // Keep the extension's field documentation and optionality; constrain
    // only the inline image bytes exposed by this app-server variant.
    let Some(Schema::Object(result)) = schema.object().properties.get_mut("result") else {
        unreachable!("ImageGenerationItem.result has an inline nullable string schema");
    };
    result
        .subschemas()
        .all_of
        .get_or_insert_with(Vec::new)
        .push(Option::<ExactOutputBase64>::json_schema(generator));
    schema.into()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct HookPromptFragment {
    pub text: String,
    pub hook_run_id: String,
}

impl ThreadItem {
    pub fn id(&self) -> &str {
        match self {
            ThreadItem::UserMessage { id, .. }
            | ThreadItem::HookPrompt { id, .. }
            | ThreadItem::AgentMessage { id, .. }
            | ThreadItem::OmittedTool { id }
            | ThreadItem::Reasoning { id, .. }
            | ThreadItem::CommandExecution { id, .. }
            | ThreadItem::FileChange { id, .. }
            | ThreadItem::McpToolCall { id, .. }
            | ThreadItem::DynamicToolCall { id, .. }
            | ThreadItem::CollabAgentToolCall { id, .. }
            | ThreadItem::SubAgentActivity { id, .. }
            | ThreadItem::ImageView { id, .. }
            | ThreadItem::Sleep { id, .. }
            | ThreadItem::EnteredReviewMode { id, .. }
            | ThreadItem::ExitedReviewMode { id, .. }
            | ThreadItem::ContextCompaction { id, .. } => id,
            ThreadItem::WebSearch(item) => &item.id,
            ThreadItem::ImageGeneration(item) => &item.id,
        }
    }

    pub fn command_output_artifact_id(&self) -> Option<&str> {
        match self {
            Self::CommandExecution {
                output_metadata: Some(metadata),
                ..
            } => metadata.raw_output_artifact_id.as_deref(),
            _ => None,
        }
    }
}

impl From<codex_protocol::items::HookPromptFragment> for HookPromptFragment {
    fn from(value: codex_protocol::items::HookPromptFragment) -> Self {
        Self {
            text: value.text,
            hook_run_id: value.hook_run_id,
        }
    }
}
