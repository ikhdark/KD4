//! Thread item representations and their corresponding streaming notifications.

mod messages;

pub use messages::*;

use super::McpToolCallError;
use super::McpToolCallResult;
use super::UserInput;
use super::base64_schema::ExactOutputBase64;
use super::shared::v2_enum_from_core;
pub use codex_extension_items::image_generation::ImageGenerationItem;
pub use codex_extension_items::web_search::WebSearchAction;
pub use codex_extension_items::web_search::WebSearchItem;
use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
use codex_protocol::items::CollabAgentToolCallStatus as CoreCollabAgentToolCallStatus;
use codex_protocol::items::CommandExecutionStatus as CoreCommandExecutionStatus;
pub use codex_protocol::items::ContextCompactionSource;
pub use codex_protocol::items::ContextCompactionStatus;
use codex_protocol::items::DynamicToolCallStatus as CoreDynamicToolCallStatus;
use codex_protocol::items::McpToolCallStatus as CoreMcpToolCallStatus;
use codex_protocol::models::MessagePhase;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::parse_command::ParsedCommand as CoreParsedCommand;
use codex_protocol::protocol::AgentStatus as CoreAgentStatus;
use codex_protocol::protocol::ExecCommandSource as CoreExecCommandSource;
use codex_protocol::protocol::ExecCommandStatus as CoreExecCommandStatus;
use codex_protocol::protocol::PatchApplyStatus as CorePatchApplyStatus;
use codex_protocol::protocol::SubAgentActivityKind as CoreSubAgentActivityKind;
use codex_protocol::protocol::SurfacedToolResult;
use codex_utils_path_uri::LegacyAppPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::path::PathBuf;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum CommandAction {
    Read {
        command: String,
        name: String,
        /// Absolute path in the executor's native path convention, not the host's.
        path: LegacyAppPathString,
    },
    ListFiles {
        command: String,
        path: Option<String>,
    },
    Search {
        command: String,
        query: Option<String>,
        path: Option<String>,
    },
    Unknown {
        command: String,
    },
}

impl CommandAction {
    pub fn into_core(self) -> CoreParsedCommand {
        match self {
            CommandAction::Read {
                command: cmd,
                name,
                path,
            } => CoreParsedCommand::Read {
                cmd,
                name,
                path: PathBuf::from(path.into_string()),
            },
            CommandAction::ListFiles { command: cmd, path } => {
                CoreParsedCommand::ListFiles { cmd, path }
            }
            CommandAction::Search {
                command: cmd,
                query,
                path,
            } => CoreParsedCommand::Search { cmd, query, path },
            CommandAction::Unknown { command: cmd } => CoreParsedCommand::Unknown { cmd },
        }
    }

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
pub struct McpToolCallAppContext {
    pub connector_id: String,
    pub link_id: Option<String>,
    pub resource_uri: Option<String>,
    pub app_name: Option<String>,
    pub template_id: Option<String>,
    pub action_name: Option<String>,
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
}

impl From<codex_protocol::items::HookPromptFragment> for HookPromptFragment {
    fn from(value: codex_protocol::items::HookPromptFragment) -> Self {
        Self {
            text: value.text,
            hook_run_id: value.hook_run_id,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CommandExecutionStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
}

impl From<CoreExecCommandStatus> for CommandExecutionStatus {
    fn from(value: CoreExecCommandStatus) -> Self {
        Self::from(&value)
    }
}

impl From<CoreCommandExecutionStatus> for CommandExecutionStatus {
    fn from(value: CoreCommandExecutionStatus) -> Self {
        match value {
            CoreCommandExecutionStatus::InProgress => Self::InProgress,
            CoreCommandExecutionStatus::Completed => Self::Completed,
            CoreCommandExecutionStatus::Failed => Self::Failed,
            CoreCommandExecutionStatus::Declined => Self::Declined,
        }
    }
}

impl From<&CoreExecCommandStatus> for CommandExecutionStatus {
    fn from(value: &CoreExecCommandStatus) -> Self {
        match value {
            CoreExecCommandStatus::Completed => CommandExecutionStatus::Completed,
            CoreExecCommandStatus::Failed => CommandExecutionStatus::Failed,
            CoreExecCommandStatus::Declined => CommandExecutionStatus::Declined,
        }
    }
}

v2_enum_from_core! {
    #[derive(Default)]
    pub enum CommandExecutionSource from CoreExecCommandSource {
        #[default]
        Agent,
        UserShell,
        UnifiedExecStartup,
        UnifiedExecInteraction,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CollabAgentTool {
    SpawnAgent,
    SendInput,
    ResumeAgent,
    Wait,
    CloseAgent,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FileUpdateChange {
    /// Legacy display spelling. Prefer `pathUri` for non-Unicode native paths.
    pub path: String,
    /// Lossless identity when native path text cannot be represented in JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path_uri: Option<codex_utils_path_uri::PathUri>,
    pub kind: PatchChangeKind,
    pub diff: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum PatchChangeKind {
    Add,
    Delete,
    Update {
        /// Legacy display spelling of the rename destination, or null for an in-place update.
        move_path: Option<PathBuf>,
        /// Lossless destination identity when `move_path` does not round-trip.
        #[serde(default, rename = "movePathUri", skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        move_path_uri: Option<codex_utils_path_uri::PathUri>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum PatchApplyStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
}

impl From<CorePatchApplyStatus> for PatchApplyStatus {
    fn from(value: CorePatchApplyStatus) -> Self {
        Self::from(&value)
    }
}

impl From<&CorePatchApplyStatus> for PatchApplyStatus {
    fn from(value: &CorePatchApplyStatus) -> Self {
        match value {
            CorePatchApplyStatus::Completed => PatchApplyStatus::Completed,
            CorePatchApplyStatus::Failed => PatchApplyStatus::Failed,
            CorePatchApplyStatus::Declined => PatchApplyStatus::Declined,
        }
    }
}

impl From<CoreMcpToolCallStatus> for McpToolCallStatus {
    fn from(value: CoreMcpToolCallStatus) -> Self {
        match value {
            CoreMcpToolCallStatus::InProgress => McpToolCallStatus::InProgress,
            CoreMcpToolCallStatus::Completed => McpToolCallStatus::Completed,
            CoreMcpToolCallStatus::Failed => McpToolCallStatus::Failed,
        }
    }
}

impl From<CoreDynamicToolCallStatus> for DynamicToolCallStatus {
    fn from(value: CoreDynamicToolCallStatus) -> Self {
        match value {
            CoreDynamicToolCallStatus::InProgress => Self::InProgress,
            CoreDynamicToolCallStatus::Completed => Self::Completed,
            CoreDynamicToolCallStatus::Failed => Self::Failed,
            CoreDynamicToolCallStatus::Cancelled => Self::Cancelled,
            CoreDynamicToolCallStatus::Unknown => Self::Unknown,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum McpToolCallStatus {
    InProgress,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum DynamicToolCallStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CollabAgentToolCallStatus {
    InProgress,
    Completed,
    Failed,
}

impl From<CoreCollabAgentTool> for CollabAgentTool {
    fn from(value: CoreCollabAgentTool) -> Self {
        match value {
            CoreCollabAgentTool::SpawnAgent => Self::SpawnAgent,
            CoreCollabAgentTool::SendInput => Self::SendInput,
            CoreCollabAgentTool::ResumeAgent => Self::ResumeAgent,
            CoreCollabAgentTool::Wait => Self::Wait,
            CoreCollabAgentTool::CloseAgent => Self::CloseAgent,
        }
    }
}

impl From<CoreCollabAgentToolCallStatus> for CollabAgentToolCallStatus {
    fn from(value: CoreCollabAgentToolCallStatus) -> Self {
        match value {
            CoreCollabAgentToolCallStatus::InProgress => Self::InProgress,
            CoreCollabAgentToolCallStatus::Completed => Self::Completed,
            CoreCollabAgentToolCallStatus::Failed => Self::Failed,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum SubAgentActivityKind {
    Started,
    Interacted,
    Interrupted,
}

impl From<CoreSubAgentActivityKind> for SubAgentActivityKind {
    fn from(value: CoreSubAgentActivityKind) -> Self {
        match value {
            CoreSubAgentActivityKind::Started => SubAgentActivityKind::Started,
            CoreSubAgentActivityKind::Interacted => SubAgentActivityKind::Interacted,
            CoreSubAgentActivityKind::Interrupted => SubAgentActivityKind::Interrupted,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CollabAgentStatus {
    PendingInit,
    Running,
    Interrupted,
    Completed,
    Errored,
    Shutdown,
    NotFound,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CollabAgentState {
    /// Execution scheduling cause, independent of lifecycle and task acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stop_cause: Option<codex_protocol::protocol::TurnExecutionStopCause>,
    pub status: CollabAgentStatus,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub surfaced_result: Option<SurfacedToolResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_agent_message: Option<String>,
}

impl From<CoreAgentStatus> for CollabAgentState {
    fn from(value: CoreAgentStatus) -> Self {
        match value {
            CoreAgentStatus::Stopped {
                last_agent_message,
                stop_cause,
            } => Self {
                stop_cause: Some(stop_cause),
                status: CollabAgentStatus::Completed,
                message: last_agent_message.clone(),
                surfaced_result: None,
                last_agent_message,
            },
            CoreAgentStatus::PendingInit => Self {
                stop_cause: None,
                status: CollabAgentStatus::PendingInit,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Running => Self {
                stop_cause: None,
                status: CollabAgentStatus::Running,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Interrupted => Self {
                stop_cause: None,
                status: CollabAgentStatus::Interrupted,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Completed(message) => {
                let last_agent_message = message.clone();
                Self {
                    status: CollabAgentStatus::Completed,
                    message,
                    surfaced_result: None,
                    stop_cause: None,
                    last_agent_message,
                }
            }
            CoreAgentStatus::CompletedWithSurface {
                last_agent_message,
                surfaced_result,
            } => {
                let message = last_agent_message.clone();
                Self {
                    status: CollabAgentStatus::Completed,
                    message,
                    surfaced_result: Some(surfaced_result),
                    stop_cause: None,
                    last_agent_message,
                }
            }
            CoreAgentStatus::Errored(message) => Self {
                stop_cause: None,
                status: CollabAgentStatus::Errored,
                message: Some(message),
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Shutdown => Self {
                stop_cause: None,
                status: CollabAgentStatus::Shutdown,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::NotFound => Self {
                stop_cause: None,
                status: CollabAgentStatus::NotFound,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum DynamicToolCallOutputContentItem {
    #[serde(rename_all = "camelCase")]
    InputText { text: String },
    #[serde(rename_all = "camelCase")]
    InputImage { image_url: String },
}

impl From<codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem>
    for DynamicToolCallOutputContentItem
{
    fn from(item: codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem) -> Self {
        match item {
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputText { text } => {
                Self::InputText { text }
            }
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputImage {
                image_url,
            } => Self::InputImage { image_url },
        }
    }
}

impl From<DynamicToolCallOutputContentItem>
    for codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem
{
    fn from(item: DynamicToolCallOutputContentItem) -> Self {
        match item {
            DynamicToolCallOutputContentItem::InputText { text } => Self::InputText { text },
            DynamicToolCallOutputContentItem::InputImage { image_url } => {
                Self::InputImage { image_url }
            }
        }
    }
}
