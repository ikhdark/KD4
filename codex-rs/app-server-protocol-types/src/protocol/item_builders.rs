//! Shared app-server item projections.
mod command_display;
mod file_changes;

use crate::protocol::v2::CollabAgentState;
use crate::protocol::v2::DynamicToolCallOutputContentItem;
use crate::protocol::v2::HookPromptFragment;
use crate::protocol::v2::ImageGenerationItem;
use crate::protocol::v2::McpToolCallAppContext;
use crate::protocol::v2::McpToolCallError;
use crate::protocol::v2::McpToolCallResult;
use crate::protocol::v2::McpToolCallStatus;
use crate::protocol::v2::PatchApplyStatus;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::UserInput;
use codex_extension_items::ExtensionItem;
use codex_protocol::items::AgentMessageContent as CoreAgentMessageContent;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::review_format::REVIEW_FALLBACK_MESSAGE;
use codex_protocol::review_format::render_review_output_text;
pub use command_display::command_actions_for_path_uri;
pub use command_display::command_display_string_for_path_uri;
pub use file_changes::convert_patch_changes;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[doc(hidden)]
pub fn review_output_text(output: Option<&ReviewOutputEvent>) -> String {
    output
        .map(render_review_output_text)
        .unwrap_or_else(|| REVIEW_FALLBACK_MESSAGE.to_string())
}

#[doc(hidden)]
impl From<CoreTurnItem> for ThreadItem {
    fn from(value: CoreTurnItem) -> Self {
        match value {
            CoreTurnItem::UserMessage(user) => ThreadItem::UserMessage {
                id: user.id,
                client_id: user.client_id,
                is_turn_start: None,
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
            CoreTurnItem::Reasoning(reasoning) => ThreadItem::Reasoning {
                id: reasoning.id,
                summary: reasoning.summary_text,
                content: reasoning.raw_content,
            },
            CoreTurnItem::CommandExecution(command) => ThreadItem::CommandExecution {
                id: command.id,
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
                        .map(|(thread_id, status)| (thread_id.to_string(), CollabAgentState::from(status)))
                        .collect(),
                }
            }
            CoreTurnItem::SubAgentActivity(activity) => ThreadItem::SubAgentActivity {
                id: activity.id,
                kind: activity.kind.into(),
                agent_thread_id: activity.agent_thread_id.to_string(),
                agent_path: String::from(activity.agent_path),
            },
            CoreTurnItem::ImageView(image) => ThreadItem::ImageView {
                id: image.id,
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
                status: compaction.status,
                source: compaction.source,
                tokens_before: compaction.tokens_before,
                tokens_after: compaction.tokens_after,
                omitted_image_count: compaction.omitted_image_count,
                retained_image_count: compaction.retained_image_count,
                omitted_text: compaction.omitted_text,
            },
        }
    }
}
