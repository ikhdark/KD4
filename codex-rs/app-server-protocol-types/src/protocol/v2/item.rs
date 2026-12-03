use super::AdditionalPermissionProfile;
use super::ExecPolicyAmendment;
use super::McpToolCallError;
use super::McpToolCallResult;
use super::NetworkApprovalContext;
use super::NetworkPolicyAmendment;
use super::UserInput;
use super::command_exec::ExactOutputBase64;
use super::shared::v2_enum_from_core;
use crate::protocol::item_builders::command_actions_for_path_uri;
use crate::protocol::item_builders::command_display_string_for_path_uri;
use crate::protocol::item_builders::convert_patch_changes;
use crate::protocol::item_builders::review_output_text;
use codex_experimental_api_macros::ExperimentalApi;
use codex_extension_items::ExtensionItem;
pub use codex_extension_items::image_generation::ImageGenerationItem;
pub use codex_extension_items::web_search::WebSearchAction;
pub use codex_extension_items::web_search::WebSearchItem;
use codex_protocol::items::AgentMessageContent as CoreAgentMessageContent;
use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
use codex_protocol::items::CollabAgentToolCallStatus as CoreCollabAgentToolCallStatus;
use codex_protocol::items::CommandExecutionStatus as CoreCommandExecutionStatus;
use codex_protocol::items::DynamicToolCallStatus as CoreDynamicToolCallStatus;
use codex_protocol::items::HistoricalAgentCompletion as CoreHistoricalAgentCompletion;
use codex_protocol::items::McpToolCallStatus as CoreMcpToolCallStatus;
use codex_protocol::items::TurnItem as CoreTurnItem;

use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::parse_command::ParsedCommand as CoreParsedCommand;
use codex_protocol::protocol::AgentStatus as CoreAgentStatus;
use codex_protocol::protocol::ExecCommandSource as CoreExecCommandSource;
use codex_protocol::protocol::ExecCommandStatus as CoreExecCommandStatus;
use codex_protocol::protocol::LegacyTaskCompletionGate as CoreLegacyTaskCompletionGate;
use codex_protocol::protocol::LegacyTaskCompletionStatus as CoreLegacyTaskCompletionStatus;
use codex_protocol::protocol::PatchApplyStatus as CorePatchApplyStatus;
use codex_protocol::protocol::ReviewDecision as CoreReviewDecision;
use codex_protocol::protocol::SubAgentActivityKind as CoreSubAgentActivityKind;
use codex_protocol::protocol::SurfacedToolResult;
use codex_utils_path_uri::LegacyAppPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_with::serde_as;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CommandExecutionApprovalDecision {
    /// User approved the command.
    Accept,
    /// User approved the command and future prompts in the same session-scoped
    /// approval cache should run without prompting.
    AcceptForSession,
    /// User approved the command, and wants to apply the proposed execpolicy amendment so future
    /// matching commands can run without prompting.
    AcceptWithExecpolicyAmendment {
        execpolicy_amendment: ExecPolicyAmendment,
    },
    /// User chose a persistent network policy rule (allow/deny) for this host.
    ApplyNetworkPolicyAmendment {
        network_policy_amendment: NetworkPolicyAmendment,
    },
    /// User denied the command. The agent will continue the turn.
    Decline,
    /// User denied the command. The turn will also be immediately interrupted.
    Cancel,
}

impl From<CoreReviewDecision> for CommandExecutionApprovalDecision {
    fn from(value: CoreReviewDecision) -> Self {
        match value {
            CoreReviewDecision::Approved => Self::Accept,
            CoreReviewDecision::ApprovedExecpolicyAmendment {
                proposed_execpolicy_amendment,
            } => Self::AcceptWithExecpolicyAmendment {
                execpolicy_amendment: proposed_execpolicy_amendment.into(),
            },
            CoreReviewDecision::ApprovedForSession => Self::AcceptForSession,
            CoreReviewDecision::NetworkPolicyAmendment {
                network_policy_amendment,
            } => Self::ApplyNetworkPolicyAmendment {
                network_policy_amendment: network_policy_amendment.into(),
            },
            CoreReviewDecision::Abort => Self::Cancel,
            CoreReviewDecision::Denied => Self::Decline,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum FileChangeApprovalDecision {
    /// User approved the file changes.
    Accept,
    /// User approved these file changes and allows reuse for the same files in the
    /// same session and approval scope. This does not grant access to a directory.
    AcceptForSession,
    /// User denied the file changes. The agent will continue the turn.
    Decline,
    /// User denied the file changes. The turn will also be immediately interrupted.
    Cancel,
}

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
    /// Proposed plan item content. The completed plan item is
    /// authoritative and may not match the concatenation of `PlanDelta` text.
    Plan {
        id: String,
        text: String,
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
        environment: Option<codex_protocol::items::EnvironmentProvenance>,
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
        #[serde(default, alias = "cellId", skip_serializing_if = "Option::is_none")]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        environment: Option<codex_protocol::items::EnvironmentProvenance>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        environment: Option<codex_protocol::items::EnvironmentProvenance>,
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
            | ThreadItem::Plan { id, .. }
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


#[doc(hidden)]
pub fn web_search_action_from_core(
    value: codex_protocol::models::WebSearchAction,
) -> WebSearchAction {
    match value {
        codex_protocol::models::WebSearchAction::Search { query, queries } => {
            WebSearchAction::Search { query, queries }
        }
        codex_protocol::models::WebSearchAction::OpenPage { url } => {
            WebSearchAction::OpenPage { url }
        }
        codex_protocol::models::WebSearchAction::FindInPage { url, pattern } => {
            WebSearchAction::FindInPage { url, pattern }
        }
        codex_protocol::models::WebSearchAction::Other => WebSearchAction::Other,
    }
}

impl From<CoreTurnItem> for ThreadItem {
    fn from(value: CoreTurnItem) -> Self {
        match value {
            CoreTurnItem::UserMessage(user) => ThreadItem::UserMessage {
                id: user.id,
                client_id: user.client_id,
                content: user
                    .content
                    .into_iter()
                    .map(UserInput::from_core_for_history)
                    .collect(),
            },
            CoreTurnItem::HookPrompt(hook_prompt) => ThreadItem::HookPrompt {
                id: hook_prompt.id,
                fragments: hook_prompt
                    .fragments
                    .into_iter()
                    .map(HookPromptFragment::from)
                    .collect(),
            },
            CoreTurnItem::AgentMessage(agent) => {
                let text = agent
                    .content
                    .into_iter()
                    .map(|entry| match entry {
                        CoreAgentMessageContent::Text { text } => text,
                    })
                    .collect::<String>();
                ThreadItem::AgentMessage {
                    id: agent.id,
                    text,
                    phase: agent.phase,
                    interruption: agent.interruption,
                }
            }
            CoreTurnItem::Plan(plan) => ThreadItem::Plan {
                id: plan.id,
                text: plan.text,
            },
            CoreTurnItem::Reasoning(reasoning) => ThreadItem::Reasoning {
                id: reasoning.id,
                summary: reasoning.summary_text,
                content: reasoning.raw_content,
            },
            CoreTurnItem::CommandExecution(command) => ThreadItem::CommandExecution {
                id: command.id,
                environment: command.environment,
                output_metadata: command.output_metadata,
                stdout: command.stdout,
                stderr: command.stderr,
                command: command_display_string_for_path_uri(&command.command, &command.cwd),
                command_actions: command_actions_for_path_uri(&command.parsed_cmd, &command.cwd),
                cwd: command.cwd.into(),
                process_id: command.process_id,
                parent_call_id: command.parent_call_id,
                parent_cell_id: command.parent_cell_id,
                runtime_tool_call_id: command.runtime_tool_call_id,
                execution_id: command.execution_id,
                source: command.source.into(),
                status: command.status.into(),
                aggregated_output: command
                    .aggregated_output
                    .filter(|output| !output.is_empty()),
                exit_code: command.exit_code,
                duration_ms: command
                    .duration
                    .and_then(|duration| i64::try_from(duration.as_millis()).ok()),
            },
            CoreTurnItem::DynamicToolCall(call) => ThreadItem::DynamicToolCall {
                id: call.id,
                namespace: call.namespace,
                tool: call.tool,
                arguments: call.arguments,
                status: call.status.into(),
                content_items: call.content_items.map(|items| {
                    items
                        .into_iter()
                        .map(DynamicToolCallOutputContentItem::from)
                        .collect()
                }),
                success: call.success,
                error: call.error,
                duration_ms: call
                    .duration
                    .and_then(|duration| i64::try_from(duration.as_millis()).ok()),
            },
            CoreTurnItem::CollabAgentToolCall(call) => {
                let mut historical = call.historical_agent_completions.unwrap_or_default();
                ThreadItem::CollabAgentToolCall {
                    id: call.id,
                    tool: call.tool.into(),
                    status: call.status.into(),
                    sender_thread_id: call.sender_thread_id.to_string(),
                    receiver_thread_ids: call
                        .receiver_thread_ids
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    prompt: call.prompt,
                    model: call.model,
                    reasoning_effort: call.reasoning_effort,
                    agents_states: call
                        .agents_states
                        .into_iter()
                        .map(|(thread_id, status)| {
                            let state = CollabAgentState::from(status);
                            let state = match historical.remove(&thread_id) {
                                Some(completion) => state.with_historical_completion(completion),
                                None => state,
                            };
                            (thread_id.to_string(), state)
                        })
                        .collect(),
                }
            }
            CoreTurnItem::SubAgentActivity(activity) => ThreadItem::SubAgentActivity {
                id: activity.id,
                kind: activity.kind.into(),
                agent_thread_id: activity.agent_thread_id.to_string(),
                agent_path: String::from(activity.agent_path),
            },
            CoreTurnItem::WebSearch(search) => ThreadItem::WebSearch(WebSearchItem {
                id: search.id,
                query: search.query,
                action: Some(web_search_action_from_core(search.action)),
                status: search.status,
                error: None,
            }),
            CoreTurnItem::ImageView(image) => ThreadItem::ImageView {
                id: image.id,
                environment: image.environment,
                path: image.path.into(),
            },
            CoreTurnItem::Sleep(sleep) => ThreadItem::Sleep {
                id: sleep.id,
                duration_ms: sleep.duration_ms,
            },
            CoreTurnItem::Extension(extension) => match extension {
                ExtensionItem::ImageGeneration(item) => ThreadItem::ImageGeneration(item),
                ExtensionItem::WebSearch(item) => ThreadItem::WebSearch(item),
            },
            CoreTurnItem::ImageGeneration(image) => {
                ThreadItem::ImageGeneration(ImageGenerationItem {
                    id: image.id,
                    status: image.status,
                    revised_prompt: image.revised_prompt,
                    result: image.result,
                    error: image.error,
                    saved_path: image.saved_path,
                    provider_usage: image.provider_usage,
                })
            }
            CoreTurnItem::EnteredReviewMode(review) => ThreadItem::EnteredReviewMode {
                id: review.id,
                review: review.user_facing_hint,
            },
            CoreTurnItem::ExitedReviewMode(review) => ThreadItem::ExitedReviewMode {
                id: review.id,
                review: review_output_text(review.review_output.as_ref()),
            },
            CoreTurnItem::FileChange(file_change) => ThreadItem::FileChange {
                id: file_change.id,
                effects: file_change.effects,
                environment: file_change.environment,
                changes: convert_patch_changes(&file_change.changes),
                status: file_change
                    .status
                    .as_ref()
                    .map(PatchApplyStatus::from)
                    .unwrap_or(PatchApplyStatus::InProgress),
            },
            CoreTurnItem::McpToolCall(mcp) => {
                let duration_ms = mcp
                    .duration
                    .and_then(|duration| i64::try_from(duration.as_millis()).ok());

                ThreadItem::McpToolCall {
                    id: mcp.id,
                    server: mcp.server,
                    tool: mcp.tool,
                    status: McpToolCallStatus::from(mcp.status),
                    arguments: mcp.arguments,
                    app_context: mcp.connector_id.map(|connector_id| McpToolCallAppContext {
                        connector_id,
                        link_id: mcp.link_id,
                        resource_uri: mcp.mcp_app_resource_uri.clone(),
                        app_name: mcp.app_name,
                        template_id: mcp.template_id,
                        action_name: mcp.action_name,
                    }),
                    mcp_app_resource_uri: mcp.mcp_app_resource_uri,
                    plugin_id: mcp.plugin_id,
                    result: mcp.result.map(McpToolCallResult::from).map(Box::new),
                    error: mcp.error.map(McpToolCallError::from),
                    duration_ms,
                }
            }
            CoreTurnItem::ContextCompaction(compaction) => ThreadItem::ContextCompaction {
                id: compaction.id,
                tokens_before: compaction.tokens_before,
                tokens_after: compaction.tokens_after,
                omitted_image_count: compaction.omitted_image_count,
                retained_image_count: compaction.retained_image_count,
                omitted_text: compaction.omitted_text,
            },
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
    /// Recorded v1 gate result, independent of the execution lifecycle status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub completion: Option<HistoricalTaskCompletionGate>,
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

/// Disposition of the retired v1 task completion gate.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum HistoricalTaskCompletionStatus {
    Passed,
    Partial,
    Blocked,
}

/// Historical diagnostics, not a live acceptance decision.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct HistoricalTaskCompletionGate {
    pub status: HistoricalTaskCompletionStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub evidence_path: Option<String>,
}

impl From<CoreLegacyTaskCompletionGate> for HistoricalTaskCompletionGate {
    fn from(value: CoreLegacyTaskCompletionGate) -> Self {
        Self {
            status: match value.status {
                CoreLegacyTaskCompletionStatus::Passed => HistoricalTaskCompletionStatus::Passed,
                CoreLegacyTaskCompletionStatus::Partial => HistoricalTaskCompletionStatus::Partial,
                CoreLegacyTaskCompletionStatus::Blocked => HistoricalTaskCompletionStatus::Blocked,
            },
            reasons: value.reasons,
            evidence_path: value.evidence_path,
        }
    }
}

impl CollabAgentState {
    fn with_historical_completion(mut self, completion: CoreHistoricalAgentCompletion) -> Self {
        // V1 derived the lifecycle and error string from this same wrapper.
        // A matching error needs the archived result and text because the
        // normalized Errored status carries neither. Otherwise current state wins.
        if self.status == CollabAgentStatus::Errored
            && self.message.as_deref() == completion.error.as_deref()
        {
            self.surfaced_result = completion.surfaced_result;
            self.last_agent_message = completion.last_agent_message;
        }
        self.completion = Some(completion.completion.into());
        self
    }
}

impl From<CoreHistoricalAgentCompletion> for CollabAgentState {
    fn from(value: CoreHistoricalAgentCompletion) -> Self {
        Self {
            completion: Some(value.completion.into()),
            stop_cause: None,
            status: if value.error.is_some() {
                CollabAgentStatus::Errored
            } else {
                CollabAgentStatus::Completed
            },
            message: value.error.or_else(|| value.last_agent_message.clone()),
            surfaced_result: value.surfaced_result,
            last_agent_message: value.last_agent_message,
        }
    }
}

impl From<CoreAgentStatus> for CollabAgentState {
    fn from(value: CoreAgentStatus) -> Self {
        match value {
            CoreAgentStatus::Stopped {
                last_agent_message,
                stop_cause,
            } => Self {
                completion: None,
                stop_cause: Some(stop_cause),
                status: CollabAgentStatus::Completed,
                message: last_agent_message.clone(),
                surfaced_result: None,
                last_agent_message,
            },
            CoreAgentStatus::PendingInit => Self {
                completion: None,
                stop_cause: None,
                status: CollabAgentStatus::PendingInit,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Running => Self {
                completion: None,
                stop_cause: None,
                status: CollabAgentStatus::Running,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Interrupted => Self {
                completion: None,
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
                    completion: None,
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
                    completion: None,
                    stop_cause: None,
                    last_agent_message,
                }
            }
            CoreAgentStatus::Errored(message) => Self {
                completion: None,
                stop_cause: None,
                status: CollabAgentStatus::Errored,
                message: Some(message),
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Shutdown => Self {
                completion: None,
                stop_cause: None,
                status: CollabAgentStatus::Shutdown,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::NotFound => Self {
                completion: None,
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
        &[("type", "mcpToolCall"), ("status", "inProgress")],
    )
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct RawResponseItemCompletedNotification {
    pub thread_id: String,
    pub turn_id: String,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Proposed plan streaming deltas for plan items. Clients should
/// not assume concatenated deltas match the completed plan item content.
pub struct PlanDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
}

// The v2 wire contract exposes indexes as JavaScript numbers. Keep the
// largest accepted index exactly distinguishable from adjacent integers.
const MAX_REASONING_PART_INDEX: i64 = 9_007_199_254_740_991;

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

#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecutionOutputDeltaNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
    /// Origin of this delta; absent only for legacy producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stream: Option<codex_protocol::protocol::ExecOutputStream>,
    /// Whether invalid UTF-8 was replaced while decoding this delta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub decoding_lossy: Option<bool>,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecutionRequestApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Unix timestamp (in milliseconds) when this approval request started.
    #[ts(type = "number")]
    pub started_at_ms: i64,
    /// Unique identifier for this specific approval callback.
    ///
    /// For regular shell/unified_exec approvals, this is null.
    ///
    /// For zsh-exec-bridge subcommand approvals, multiple callbacks can belong to
    /// one parent `itemId`, so `approvalId` is a distinct opaque callback id
    /// (a UUID) used to disambiguate routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub approval_id: Option<String>,
    /// Environment in which the command will run.
    #[serde(default)]
    pub environment_id: Option<String>,
    /// Optional explanatory reason (e.g. request for network access).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub reason: Option<String>,
    /// Optional context for a managed-network approval prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub network_approval_context: Option<NetworkApprovalContext>,
    /// The command to be executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub command: Option<String>,
    /// The command's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub cwd: Option<LegacyAppPathString>,
    /// Best-effort parsed command actions for friendly display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub command_actions: Option<Vec<CommandAction>>,
    /// Optional additional permissions requested for this command.
    #[experimental("item/commandExecution/requestApproval.additionalPermissions")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub additional_permissions: Option<AdditionalPermissionProfile>,
    /// Optional proposed execpolicy amendment to allow similar commands without prompting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    /// Optional proposed network policy amendments (allow/deny host) for future requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub proposed_network_policy_amendments: Option<Vec<NetworkPolicyAmendment>>,
    /// Ordered list of decisions the client may present for this prompt.
    /// If supplied, it must contain at least one decision. Omission or null
    /// retains legacy defaults; an empty list must never imply approval.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_available_decisions"
    )]
    #[schemars(length(min = 1))]
    #[ts(optional = nullable)]
    pub available_decisions: Option<Vec<CommandExecutionApprovalDecision>>,
}

fn deserialize_available_decisions<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<CommandExecutionApprovalDecision>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let decisions = Option::<Vec<CommandExecutionApprovalDecision>>::deserialize(deserializer)?;
    if decisions.as_ref().is_some_and(Vec::is_empty) {
        return Err(serde::de::Error::custom(
            "availableDecisions must not be empty",
        ));
    }
    Ok(decisions)
}

impl CommandExecutionRequestApprovalParams {
    pub fn strip_experimental_fields(&mut self) {
        // TODO: Avoid hardcoding individual experimental fields here.
        // We need a generic outbound compatibility design for stripping or
        // otherwise handling experimental server->client payloads.
        self.additional_permissions = None;
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecutionRequestApprovalResponse {
    pub decision: CommandExecutionApprovalDecision,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct FileChangeRequestApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Unix timestamp (in milliseconds) when this approval request started.
    #[ts(type = "number")]
    pub started_at_ms: i64,
    /// Optional explanatory reason (e.g. request for extra write access).
    #[ts(optional = nullable)]
    pub reason: Option<String>,
    /// Legacy root hint. Current patch approvals do not grant directory-wide
    /// writes; `acceptForSession` applies only to the approved files.
    #[ts(optional = nullable)]
    pub grant_root: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub struct FileChangeRequestApprovalResponse {
    pub decision: FileChangeApprovalDecision,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct DynamicToolCallParams {
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub namespace: Option<String>,
    pub tool: String,
    pub arguments: JsonValue,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct DynamicToolCallResponse {
    pub content_items: Vec<DynamicToolCallOutputContentItem>,
    pub success: bool,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Defines a single selectable option for request_user_input.
pub struct ToolRequestUserInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Represents one request_user_input question and its required options.
pub struct ToolRequestUserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub is_other: bool,
    #[serde(default)]
    pub is_secret: bool,
    pub options: Option<Vec<ToolRequestUserInputOption>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Params sent with a request_user_input event.
pub struct ToolRequestUserInputParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Question IDs must be unique within this request: each ID has one entry
    /// in the response's `answers` map.
    #[serde(deserialize_with = "deserialize_user_input_questions")]
    pub questions: Vec<ToolRequestUserInputQuestion>,
    /// Keep the prompt open without auto-resolution until the user responds or cancels.
    #[serde(default)]
    pub is_blocking: bool,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub auto_resolution_ms: Option<u64>,
}

fn deserialize_user_input_questions<'de, D>(
    deserializer: D,
) -> Result<Vec<ToolRequestUserInputQuestion>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let questions = Vec::<ToolRequestUserInputQuestion>::deserialize(deserializer)?;
    let mut ids = HashSet::with_capacity(questions.len());
    if questions
        .iter()
        .any(|question| !ids.insert(question.id.as_str()))
    {
        return Err(serde::de::Error::custom("question IDs must be unique"));
    }
    Ok(questions)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Captures a user's answer to a request_user_input question.
pub struct ToolRequestUserInputAnswer {
    pub answers: Vec<String>,
    /// Zero-based index of an actual displayed choice, never of typed Other text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub selected_option_index: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Response payload mapping question ids to answers.
pub struct ToolRequestUserInputResponse {
    pub answers: HashMap<String, ToolRequestUserInputAnswer>,
    /// Legacy interruption flag, also a veto on accepting a modern answer.
    #[serde(default)]
    pub interrupted: bool,
    /// Absent or null for legacy clients. An interrupted or transport-error
    /// disposition is treated as an interruption even if the flag is false.
    /// An answered disposition with the flag set is treated as interrupted,
    /// not accepted. Timeout, skip and transport failure never imply approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub disposition: Option<codex_protocol::request_user_input::RequestUserInputDisposition>,
}
