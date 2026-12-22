//! Shared app-server item projections.
use crate::protocol::v2::CollabAgentState;
use crate::protocol::v2::CommandAction;
use crate::protocol::v2::DynamicToolCallOutputContentItem;
use crate::protocol::v2::FileUpdateChange;
use crate::protocol::v2::HookPromptFragment;
use crate::protocol::v2::ImageGenerationItem;
use crate::protocol::v2::McpToolCallAppContext;
use crate::protocol::v2::McpToolCallError;
use crate::protocol::v2::McpToolCallResult;
use crate::protocol::v2::McpToolCallStatus;
use crate::protocol::v2::PatchApplyStatus;
use crate::protocol::v2::PatchChangeKind;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::UserInput;
use codex_extension_items::ExtensionItem;
use codex_protocol::items::AgentMessageContent as CoreAgentMessageContent;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::parse_command::ParsedCommand;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::review_format::REVIEW_FALLBACK_MESSAGE;
use codex_protocol::review_format::render_review_output_text;
use codex_shell_command::parse_command::shlex_join;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::is_windows_absolute_path;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::warn;

#[doc(hidden)]
pub fn review_output_text(output: Option<&ReviewOutputEvent>) -> String {
    output
        .map(render_review_output_text)
        .unwrap_or_else(|| REVIEW_FALLBACK_MESSAGE.to_string())
}

/// Format argv for app-server command presentation without changing execution semantics.
///
/// Commands whose executable is an absolute Windows path use Windows argv quoting so
/// backslashes remain readable and arguments still round-trip through the CRT parsing rules.
/// Other commands keep the existing POSIX-style display, including its NUL-byte placeholder.
pub fn command_display_string(command: &[String]) -> String {
    command_display_string_with_convention(command, command.first().is_some_and(|program| is_windows_absolute_path(program)))
}

/// Format using the executor's path convention, including PATH-resolved programs.
pub fn command_display_string_for_path_uri(command: &[String], cwd: &PathUri) -> String {
    command_display_string_with_convention(command, cwd.infer_path_convention() == Some(PathConvention::Windows))
}

fn command_display_string_with_convention(command: &[String], windows: bool) -> String {
    if command.iter().any(|arg| arg.contains('\0')) {
        return shlex_join(command);
    }

    if windows {
        command
            .iter()
            .map(|arg| codex_shell_command::quote_windows_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        shlex_join(command)
    }
}

/// Projects display actions using the executor's cwd and path convention.
pub fn command_actions_for_path_uri(
    parsed_cmd: &[ParsedCommand],
    cwd: &PathUri,
) -> Vec<CommandAction> {
    // Preserve native non-UTF-8 paths; foreign paths must be resolved using the
    // executor's convention rather than the app-server host's filesystem.
    let is_native = cwd.infer_path_convention() == Some(PathConvention::native());
    let native_cwd = if is_native {
        match cwd.to_abs_path() {
            Ok(path) => Some(path),
            Err(error) => {
                warn!(%cwd, %error, "cannot resolve native command cwd");
                None
            }
        }
    } else {
        None
    };

    parsed_cmd
        .iter()
        .cloned()
        .filter_map(|parsed| match parsed {
            ParsedCommand::Read { cmd, name, path } => {
                let resolved = if is_native {
                    // The parsed operand is literal. In particular, a quoted or
                    // direct-argv `~` is a name beneath the executor cwd, not home.
                    AbsolutePathBuf::resolve_literal_path_against_base(
                        &path,
                        native_cwd.as_ref()?,
                    )
                    .into()
                } else {
                    match cwd.join(path.to_string_lossy().as_ref()) {
                        Ok(path) => path.into(),
                        Err(error) => {
                            warn!(%cwd, %error, "cannot resolve executor read command path");
                            return None;
                        }
                    }
                };
                Some(CommandAction::Read {
                    command: cmd,
                    name,
                    path: resolved,
                })
            }
            ParsedCommand::ListFiles { cmd, path } => {
                Some(CommandAction::ListFiles { command: cmd, path })
            }
            ParsedCommand::Search { cmd, query, path } => Some(CommandAction::Search {
                command: cmd,
                query,
                path,
            }),
            ParsedCommand::Unknown { cmd } => Some(CommandAction::Unknown { command: cmd }),
        })
        .collect()
}

pub fn convert_patch_changes(changes: &HashMap<PathBuf, FileChange>) -> Vec<FileUpdateChange> {
    let mut ordered: Vec<_> = changes
        .iter()
        .map(|(path, change)| (path.to_string_lossy(), path, change))
        .collect();
    // Preserve display order, but do not let the input map order decide ties:
    // the remote preview spends its text budget in this order.
    ordered.sort_unstable_by(|(a_display, a_path, _), (b_display, b_path, _)| {
        a_display
            .cmp(b_display)
            .then_with(|| a_path.as_os_str().cmp(b_path.as_os_str()))
    });
    ordered
        .into_iter()
        .map(|(display, path, change)| FileUpdateChange {
            path: display.into_owned(),
            path_uri: if path.to_str().is_none() {
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(path)
                    .ok()
                    .map(|path| PathUri::from_abs_path(&path))
            } else {
                None
            },
            kind: map_patch_change_kind(change),
            diff: format_file_change_diff(change),
        })
        .collect()
}

fn map_patch_change_kind(change: &FileChange) -> PatchChangeKind {
    match change {
        FileChange::Add { .. } => PatchChangeKind::Add,
        FileChange::Delete { .. } => PatchChangeKind::Delete,
        FileChange::Update {
            move_path,
            move_path_uri,
            ..
        } => PatchChangeKind::Update {
            move_path: move_path.clone(),
            move_path_uri: move_path_uri.clone(),
        },
    }
}

fn format_file_change_diff(change: &FileChange) -> String {
    match change {
        FileChange::Add { content } => content.clone(),
        FileChange::Delete { content } => content.clone(),
        FileChange::Update {
            unified_diff,
            move_path,
            ..
        } => {
            if let Some(path) = move_path {
                format!("{unified_diff}\n\nMoved to: {}", path.display())
            } else {
                unified_diff.clone()
            }
        }
    }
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
