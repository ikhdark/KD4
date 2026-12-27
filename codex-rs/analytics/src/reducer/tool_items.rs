//! Map tracked tool notifications to analytics facts, counts, and event payloads.

use super::ConnectionState;
use super::ItemReviewSummary;
use super::ThreadAnalyticsState;
use super::ThreadMetadataState;
use super::TurnToolCounts;
use super::observed_duration_ms;
use crate::events::CodexCollabAgentToolCallEventParams;
use crate::events::CodexCollabAgentToolCallEventRequest;
use crate::events::CodexCommandExecutionEventParams;
use crate::events::CodexCommandExecutionEventRequest;
use crate::events::CodexDynamicToolCallEventParams;
use crate::events::CodexDynamicToolCallEventRequest;
use crate::events::CodexFileChangeEventParams;
use crate::events::CodexFileChangeEventRequest;
use crate::events::CodexImageGenerationEventParams;
use crate::events::CodexImageGenerationEventRequest;
use crate::events::CodexMcpToolCallEventParams;
use crate::events::CodexMcpToolCallEventRequest;
use crate::events::CodexToolItemEventBase;
use crate::events::CodexWebSearchEventParams;
use crate::events::CodexWebSearchEventRequest;
use crate::events::FinalApprovalOutcome;
use crate::events::ToolItemFailureKind;
use crate::events::ToolItemTerminalStatus;
use crate::events::TrackEventRequest;
use crate::events::WebSearchActionKind;
use crate::option_i64_to_u64;
use crate::serialize_enum_as_string;
use crate::usize_to_u64;
use codex_app_server_protocol_types::CollabAgentStatus;
use codex_app_server_protocol_types::CollabAgentTool;
use codex_app_server_protocol_types::CollabAgentToolCallStatus;
use codex_app_server_protocol_types::CommandAction;
use codex_app_server_protocol_types::CommandExecutionSource;
use codex_app_server_protocol_types::CommandExecutionStatus;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::DynamicToolCallStatus;
use codex_app_server_protocol_types::McpToolCallStatus;
use codex_app_server_protocol_types::PatchApplyStatus;
use codex_app_server_protocol_types::PatchChangeKind;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::WebSearchAction;
use codex_protocol::protocol::AskForApproval;

pub(crate) fn tracked_tool_item_id(item: &ThreadItem) -> Option<&str> {
    match item {
        ThreadItem::CommandExecution { id, .. }
        | ThreadItem::FileChange { id, .. }
        | ThreadItem::McpToolCall { id, .. }
        | ThreadItem::DynamicToolCall { id, .. }
        | ThreadItem::CollabAgentToolCall { id, .. } => Some(id),
        ThreadItem::WebSearch(item) => Some(&item.id),
        ThreadItem::ImageGeneration(item) => Some(&item.id),
        ThreadItem::UserMessage { .. }
        | ThreadItem::HookPrompt { .. }
        | ThreadItem::AgentMessage { .. }
        | ThreadItem::OmittedTool { .. }
        | ThreadItem::Reasoning { .. }
        | ThreadItem::SubAgentActivity { .. }
        | ThreadItem::ImageView { .. }
        | ThreadItem::Sleep { .. }
        | ThreadItem::EnteredReviewMode { .. }
        | ThreadItem::ExitedReviewMode { .. }
        | ThreadItem::ContextCompaction { .. } => None,
    }
}

pub(crate) struct AnalyticsToolItem {
    pub(super) id: String,
    terminal_status: Option<ToolItemTerminalStatus>,
    execution_duration_ms: Option<u64>,
    kind: ToolAnalyticsKind,
}

enum ToolAnalyticsKind {
    Command { source: CommandExecutionSource, exit_code: Option<i32>, actions: CommandActionCounts },
    FileChange { total: u64, counts: FileChangeCounts },
    Mcp { server: String, tool: String, error_present: bool, plugin_id: Option<String> },
    Dynamic { tool: String, success: Option<bool>, counts: Option<DynamicContentCounts> },
    Collab {
        tool: CollabAgentTool,
        sender_thread_id: String,
        receiver_thread_ids: Vec<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        agent_state_count: u64,
        completed_agent_count: u64,
        failed_agent_count: u64,
    },
    WebSearch { action: Option<WebSearchActionKind>, query_present: bool, query_count: Option<u64> },
    ImageGeneration { revised_prompt_present: bool, saved_path_present: bool },
}

pub(crate) fn analytics_tool_item(item: &ThreadItem) -> Option<AnalyticsToolItem> {
    let id = tracked_tool_item_id(item)?.to_string();
    let (terminal_status, duration_ms, kind) = match item {
        ThreadItem::CommandExecution { source, status, command_actions, exit_code, duration_ms, output_metadata, .. } => (
            if *status == CommandExecutionStatus::Failed
                && output_metadata.as_ref().is_some_and(codex_protocol::items::CommandExecutionOutputMetadata::stopped_on_request)
            {
                Some(ToolItemTerminalStatus::Interrupted)
            } else {
                command_execution_status(status)
            },
            *duration_ms,
            ToolAnalyticsKind::Command { source: *source, exit_code: *exit_code, actions: command_action_counts(command_actions) },
        ),
        ThreadItem::FileChange { changes, status, .. } => (
            patch_apply_status(status), None,
            ToolAnalyticsKind::FileChange { total: usize_to_u64(changes.len()), counts: file_change_counts(changes) },
        ),
        ThreadItem::McpToolCall { server, tool, status, plugin_id, error, duration_ms, .. } => (
            mcp_tool_call_status(status), *duration_ms,
            ToolAnalyticsKind::Mcp { server: server.clone(), tool: tool.clone(), error_present: error.is_some(), plugin_id: plugin_id.clone() },
        ),
        ThreadItem::DynamicToolCall { tool, status, content_items, success, duration_ms, .. } => (
            dynamic_tool_call_status(status), *duration_ms,
            ToolAnalyticsKind::Dynamic { tool: tool.clone(), success: *success, counts: content_items.as_deref().map(dynamic_content_counts) },
        ),
        ThreadItem::CollabAgentToolCall { tool, status, sender_thread_id, receiver_thread_ids, model, reasoning_effort, agents_states, .. } => {
            let mut completed_agent_count = 0;
            let mut failed_agent_count = 0;
            for state in agents_states.values() {
                match state.status {
                    CollabAgentStatus::Completed => completed_agent_count += 1,
                    CollabAgentStatus::Errored | CollabAgentStatus::Shutdown | CollabAgentStatus::NotFound => failed_agent_count += 1,
                    CollabAgentStatus::PendingInit | CollabAgentStatus::Running | CollabAgentStatus::Interrupted => {}
                }
            }
            (collab_tool_call_status(status), None, ToolAnalyticsKind::Collab {
                tool: tool.clone(),
                sender_thread_id: sender_thread_id.clone(),
                receiver_thread_ids: receiver_thread_ids.clone(),
                model: model.clone(),
                reasoning_effort: reasoning_effort.as_ref().and_then(serialize_enum_as_string),
                agent_state_count: usize_to_u64(agents_states.len()),
                completed_agent_count,
                failed_agent_count,
            })
        }
        ThreadItem::WebSearch(item) => (
            item.terminal_status().map(|status| match status {
                codex_protocol::items::WebSearchTerminal::Failed => ToolItemTerminalStatus::Failed,
                codex_protocol::items::WebSearchTerminal::Cancelled => ToolItemTerminalStatus::Interrupted,
                codex_protocol::items::WebSearchTerminal::Completed => ToolItemTerminalStatus::Completed,
            }), None,
            ToolAnalyticsKind::WebSearch {
                action: item.action.as_ref().map(web_search_action_kind),
                query_present: !item.query.trim().is_empty(),
                query_count: web_search_query_count(&item.query, item.action.as_ref()),
            },
        ),
        ThreadItem::ImageGeneration(item) => (
            image_generation_status(&item.status), None,
            ToolAnalyticsKind::ImageGeneration {
                revised_prompt_present: item.revised_prompt.is_some(),
                saved_path_present: item.saved_path.is_some(),
            },
        ),
        _ => return None,
    };
    Some(AnalyticsToolItem { id, terminal_status, execution_duration_ms: option_i64_to_u64(duration_ms), kind })
}

impl TurnToolCounts {
    pub(super) fn record(&mut self, item: &AnalyticsToolItem) {
        match &item.kind {
            ToolAnalyticsKind::Command { .. } => self.shell_command += 1,
            ToolAnalyticsKind::FileChange { .. } => self.file_change += 1,
            ToolAnalyticsKind::Mcp { .. } => self.mcp_tool_call += 1,
            ToolAnalyticsKind::Dynamic { .. } => self.dynamic_tool_call += 1,
            ToolAnalyticsKind::Collab { .. } => self.subagent_tool_call += 1,
            ToolAnalyticsKind::WebSearch { .. } => self.web_search += 1,
            ToolAnalyticsKind::ImageGeneration { .. } => self.image_generation += 1,
        }
        self.total += 1;
    }
}

pub(super) struct ToolItemEventInput<'a> {
    pub(super) thread_id: &'a str,
    pub(super) turn_id: &'a str,
    pub(super) item: &'a AnalyticsToolItem,
    pub(super) started_at_ms: u64,
    pub(super) completed_at_ms: u64,
    pub(super) terminal_status_override: Option<ToolItemTerminalStatus>,
    pub(super) review_history_complete: bool,
    pub(super) approval_policy: Option<&'a AskForApproval>,
    pub(super) connection_state: &'a ConnectionState,
    pub(super) thread_state: &'a ThreadAnalyticsState,
    pub(super) thread_metadata: &'a ThreadMetadataState,
    pub(super) review_summary: Option<&'a ItemReviewSummary>,
}

pub(super) fn tool_item_event(input: ToolItemEventInput<'_>) -> Option<TrackEventRequest> {
    match &input.item.kind {
        ToolAnalyticsKind::Command { source, exit_code, actions: action_counts } => {
            let base = tool_item_base(&input, command_execution_tool_name(*source))?;
            Some(TrackEventRequest::CommandExecution(
                CodexCommandExecutionEventRequest {
                    event_type: "codex_command_execution_event",
                    event_params: CodexCommandExecutionEventParams {
                        base,
                        command_execution_source: *source,
                        exit_code: *exit_code,
                        command_total_action_count: action_counts.total,
                        command_read_action_count: action_counts.read,
                        command_list_files_action_count: action_counts.list_files,
                        command_search_action_count: action_counts.search,
                        command_unknown_action_count: action_counts.unknown,
                    },
                },
            ))
        }
        ToolAnalyticsKind::FileChange { total, counts } => {
            let base = tool_item_base(&input, "apply_patch")?;
            Some(TrackEventRequest::FileChange(CodexFileChangeEventRequest {
                event_type: "codex_file_change_event",
                event_params: CodexFileChangeEventParams {
                    base,
                    file_change_count: *total,
                    file_add_count: counts.add,
                    file_update_count: counts.update,
                    file_delete_count: counts.delete,
                    file_move_count: counts.move_,
                },
            }))
        }
        ToolAnalyticsKind::Mcp { server, tool, error_present, plugin_id } => {
            let base = tool_item_base(&input, tool)?;
            Some(TrackEventRequest::McpToolCall(
                CodexMcpToolCallEventRequest {
                    event_type: "codex_mcp_tool_call_event",
                    event_params: CodexMcpToolCallEventParams {
                        base,
                        mcp_server_name: server.clone(),
                        mcp_tool_name: tool.clone(),
                        mcp_error_present: *error_present,
                        plugin_id: plugin_id.clone(),
                    },
                },
            ))
        }
        ToolAnalyticsKind::Dynamic { tool, success, counts } => {
            let base = tool_item_base(&input, tool)?;
            Some(TrackEventRequest::DynamicToolCall(
                CodexDynamicToolCallEventRequest {
                    event_type: "codex_dynamic_tool_call_event",
                    event_params: CodexDynamicToolCallEventParams {
                        base,
                        dynamic_tool_name: tool.clone(),
                        success: *success,
                        output_content_item_count: counts.map(|counts| counts.total),
                        output_text_item_count: counts.map(|counts| counts.text),
                        output_image_item_count: counts.map(|counts| counts.image),
                    },
                },
            ))
        }
        ToolAnalyticsKind::Collab { tool, sender_thread_id, receiver_thread_ids, model, reasoning_effort, agent_state_count, completed_agent_count, failed_agent_count } => {
            let base = tool_item_base(&input, collab_agent_tool_name(tool))?;
            Some(TrackEventRequest::CollabAgentToolCall(
                CodexCollabAgentToolCallEventRequest {
                    event_type: "codex_collab_agent_tool_call_event",
                    event_params: CodexCollabAgentToolCallEventParams {
                        base,
                        sender_thread_id: sender_thread_id.clone(),
                        receiver_thread_count: usize_to_u64(receiver_thread_ids.len()),
                        receiver_thread_ids: Some(receiver_thread_ids.clone()),
                        requested_model: model.clone(),
                        requested_reasoning_effort: reasoning_effort.clone(),
                        agent_state_count: Some(*agent_state_count),
                        completed_agent_count: Some(*completed_agent_count),
                        failed_agent_count: Some(*failed_agent_count),
                    },
                },
            ))
        }
        ToolAnalyticsKind::WebSearch { action, query_present, query_count } => {
            let base = tool_item_base(&input, "web_search")?;
            Some(TrackEventRequest::WebSearch(CodexWebSearchEventRequest {
                event_type: "codex_web_search_event",
                event_params: CodexWebSearchEventParams {
                    base,
                    web_search_action: *action,
                    query_present: *query_present,
                    query_count: *query_count,
                },
            }))
        }
        ToolAnalyticsKind::ImageGeneration { revised_prompt_present, saved_path_present } => {
            let base = tool_item_base(&input, "image_generation")?;
            Some(TrackEventRequest::ImageGeneration(
                CodexImageGenerationEventRequest {
                    event_type: "codex_image_generation_event",
                    event_params: CodexImageGenerationEventParams {
                        base,
                        revised_prompt_present: *revised_prompt_present,
                        saved_path_present: *saved_path_present,
                    },
                },
            ))
        }
    }
}

#[derive(Default)]
struct CommandActionCounts {
    total: u64,
    read: u64,
    list_files: u64,
    search: u64,
    unknown: u64,
}

fn command_action_counts(command_actions: &[CommandAction]) -> CommandActionCounts {
    let mut counts = CommandActionCounts {
        total: usize_to_u64(command_actions.len()),
        ..Default::default()
    };
    for action in command_actions {
        match action {
            CommandAction::Read { .. } => counts.read += 1,
            CommandAction::ListFiles { .. } => counts.list_files += 1,
            CommandAction::Search { .. } => counts.search += 1,
            CommandAction::Unknown { .. } => counts.unknown += 1,
        }
    }
    counts
}

fn tool_item_base(
    context: &ToolItemEventInput<'_>,
    tool_name: &str,
) -> Option<CodexToolItemEventBase> {
    // An abandoned item inherits the turn status, not a reported tool failure.
    let (terminal_status, reported_failure) = match context.terminal_status_override {
        Some(status) => (status, None),
        None => {
            let status = context.item.terminal_status?;
            (status, reported_failure_kind(status))
        }
    };
    let thread_metadata = context.thread_metadata;
    let review_summary = context.review_summary.cloned().unwrap_or_default();
    let (default_approval, default_failure) =
        outcome_without_review(context.approval_policy, terminal_status);
    let final_approval_outcome = if context.review_history_complete {
        review_summary.final_approval_outcome.unwrap_or(default_approval)
    } else {
        FinalApprovalOutcome::Unknown
    };
    let failure_kind = if matches!(terminal_status, ToolItemTerminalStatus::Completed) {
        None
    } else if !context.review_history_complete {
        reported_failure
    } else {
        review_summary
            .final_failure_kind
            .or(default_failure.filter(|_| review_summary.review_count == 0))
            .or(reported_failure)
    };
    Some(CodexToolItemEventBase {
        thread_id: context.thread_id.to_string(),
        turn_id: context.turn_id.to_string(),
        item_id: context.item.id.clone(),
        app_server_client: context
            .thread_state
            .app_server_client(context.connection_state),
        runtime: context.connection_state.runtime.clone(),
        thread_source: thread_metadata.thread_source.clone(),
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        tool_name: tool_name.to_string(),
        started_at_ms: context.started_at_ms,
        completed_at_ms: context.completed_at_ms,
        // duration_ms reflects item lifecycle observed by app-server. For web
        // search and image generation in particular, that can be narrower than
        // full upstream execution time.
        duration_ms: observed_duration_ms(context.started_at_ms, context.completed_at_ms),
        execution_duration_ms: context.item.execution_duration_ms,
        review_history_complete: context.review_history_complete,
        review_count: review_summary.review_count,
        user_review_count: review_summary.user_review_count,
        final_approval_outcome,
        terminal_status,
        failure_kind,
        requested_additional_permissions: review_summary.requested_additional_permissions,
        requested_network_access: review_summary.requested_network_access,
    })
}

fn outcome_without_review(
    approval_policy: Option<&AskForApproval>,
    terminal_status: ToolItemTerminalStatus,
) -> (FinalApprovalOutcome, Option<ToolItemFailureKind>) {
    match (approval_policy, terminal_status) {
        (Some(AskForApproval::Never), ToolItemTerminalStatus::Rejected) => (
            FinalApprovalOutcome::PolicyForbidden,
            Some(ToolItemFailureKind::PolicyForbidden),
        ),
        (Some(AskForApproval::Never), _) => (FinalApprovalOutcome::ConfigAllowed, None),
        (Some(_), _) => (FinalApprovalOutcome::NotNeeded, None),
        (None, _) => (FinalApprovalOutcome::Unknown, None),
    }
}

fn reported_failure_kind(status: ToolItemTerminalStatus) -> Option<ToolItemFailureKind> {
    match status {
        ToolItemTerminalStatus::Failed => Some(ToolItemFailureKind::ToolError),
        ToolItemTerminalStatus::Rejected => Some(ToolItemFailureKind::ApprovalDenied),
        ToolItemTerminalStatus::Completed
        | ToolItemTerminalStatus::Interrupted
        | ToolItemTerminalStatus::Unknown => None,
    }
}

fn command_execution_tool_name(source: CommandExecutionSource) -> &'static str {
    match source {
        CommandExecutionSource::UnifiedExecStartup
        | CommandExecutionSource::UnifiedExecInteraction => "unified_exec",
        CommandExecutionSource::UserShell => "user_shell",
        CommandExecutionSource::Agent => "shell",
    }
}

fn command_execution_status(status: &CommandExecutionStatus) -> Option<ToolItemTerminalStatus> {
    match status {
        CommandExecutionStatus::InProgress => None,
        CommandExecutionStatus::Completed => Some(ToolItemTerminalStatus::Completed),
        CommandExecutionStatus::Failed => Some(ToolItemTerminalStatus::Failed),
        CommandExecutionStatus::Declined => Some(ToolItemTerminalStatus::Rejected),
    }
}

fn patch_apply_status(status: &PatchApplyStatus) -> Option<ToolItemTerminalStatus> {
    match status {
        PatchApplyStatus::InProgress => None,
        PatchApplyStatus::Completed => Some(ToolItemTerminalStatus::Completed),
        PatchApplyStatus::Failed => Some(ToolItemTerminalStatus::Failed),
        PatchApplyStatus::Declined => Some(ToolItemTerminalStatus::Rejected),
    }
}

fn mcp_tool_call_status(status: &McpToolCallStatus) -> Option<ToolItemTerminalStatus> {
    match status {
        McpToolCallStatus::InProgress => None,
        McpToolCallStatus::Completed => Some(ToolItemTerminalStatus::Completed),
        McpToolCallStatus::Failed => Some(ToolItemTerminalStatus::Failed),
    }
}

fn dynamic_tool_call_status(status: &DynamicToolCallStatus) -> Option<ToolItemTerminalStatus> {
    match status {
        DynamicToolCallStatus::InProgress => None,
        DynamicToolCallStatus::Cancelled => Some(ToolItemTerminalStatus::Interrupted),
        DynamicToolCallStatus::Unknown => Some(ToolItemTerminalStatus::Unknown),
        DynamicToolCallStatus::Completed => Some(ToolItemTerminalStatus::Completed),
        DynamicToolCallStatus::Failed => Some(ToolItemTerminalStatus::Failed),
    }
}

fn collab_tool_call_status(status: &CollabAgentToolCallStatus) -> Option<ToolItemTerminalStatus> {
    match status {
        CollabAgentToolCallStatus::InProgress => None,
        CollabAgentToolCallStatus::Completed => Some(ToolItemTerminalStatus::Completed),
        CollabAgentToolCallStatus::Failed => Some(ToolItemTerminalStatus::Failed),
    }
}

fn image_generation_status(status: &str) -> Option<ToolItemTerminalStatus> {
    use codex_protocol::items::ImageGenerationStatus;

    match ImageGenerationStatus::from_wire(status) {
        Some(ImageGenerationStatus::InProgress) => None,
        Some(ImageGenerationStatus::Failed) => Some(ToolItemTerminalStatus::Failed),
        // Preserve the terminal fallback for provider-defined values.
        Some(ImageGenerationStatus::Completed) | None => Some(ToolItemTerminalStatus::Completed),
    }
}

fn collab_agent_tool_name(tool: &CollabAgentTool) -> &'static str {
    match tool {
        CollabAgentTool::SpawnAgent => "spawn_agent",
        CollabAgentTool::SendInput => "send_input",
        CollabAgentTool::ResumeAgent => "resume_agent",
        CollabAgentTool::Wait => "wait_agent",
        CollabAgentTool::CloseAgent => "close_agent",
    }
}

#[derive(Default)]
struct FileChangeCounts {
    add: u64,
    update: u64,
    delete: u64,
    move_: u64,
}

fn file_change_counts(changes: &[codex_app_server_protocol_types::FileUpdateChange]) -> FileChangeCounts {
    let mut counts = FileChangeCounts::default();
    for change in changes {
        match &change.kind {
            PatchChangeKind::Add => counts.add += 1,
            PatchChangeKind::Delete => counts.delete += 1,
            PatchChangeKind::Update {
                move_path: Some(_), ..
            }
            | PatchChangeKind::Update {
                move_path_uri: Some(_), ..
            } => counts.move_ += 1,
            PatchChangeKind::Update { .. } => counts.update += 1,
        }
    }
    counts
}

#[derive(Clone, Copy)]
struct DynamicContentCounts {
    total: u64,
    text: u64,
    image: u64,
}

fn dynamic_content_counts(items: &[DynamicToolCallOutputContentItem]) -> DynamicContentCounts {
    let mut text = 0;
    let mut image = 0;
    for item in items {
        match item {
            DynamicToolCallOutputContentItem::InputText { .. } => text += 1,
            DynamicToolCallOutputContentItem::InputImage { .. } => image += 1,
        }
    }
    DynamicContentCounts {
        total: usize_to_u64(items.len()),
        text,
        image,
    }
}

fn web_search_action_kind(action: &WebSearchAction) -> WebSearchActionKind {
    match action {
        WebSearchAction::Search { .. } => WebSearchActionKind::Search,
        WebSearchAction::OpenPage { .. } => WebSearchActionKind::OpenPage,
        WebSearchAction::FindInPage { .. } => WebSearchActionKind::FindInPage,
        WebSearchAction::Other => WebSearchActionKind::Other,
    }
}

fn web_search_query_count(query: &str, action: Option<&WebSearchAction>) -> Option<u64> {
    match action {
        Some(WebSearchAction::Search { query, queries }) => queries
            .as_ref()
            .map(|queries| usize_to_u64(queries.len()))
            .or_else(|| query.as_ref().map(|_| 1)),
        Some(WebSearchAction::OpenPage { .. })
        | Some(WebSearchAction::FindInPage { .. })
        | Some(WebSearchAction::Other) => None,
        None => (!query.trim().is_empty()).then_some(1),
    }
}
