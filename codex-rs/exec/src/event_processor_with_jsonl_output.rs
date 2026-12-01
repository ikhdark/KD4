use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::WebSearchAction as AppServerWebSearchAction;
use codex_core::config::Config;
use codex_protocol::models::WebSearchAction;
use codex_protocol::protocol::SessionConfiguredEvent;

pub use crate::event_processor::CodexStatus;
use crate::event_processor::EventProcessor;
use crate::event_processor::bounded_progress_text;
use crate::event_processor::handle_last_message;
use crate::exec_events::AgentMessageItem;
use crate::exec_events::CodeModeCellItem;
use crate::exec_events::CodeModeCellStatus;
use crate::exec_events::CodeModeToolCallItem;
use crate::exec_events::CollabAgentState;
use crate::exec_events::CollabAgentStatus;
use crate::exec_events::CollabTool;
use crate::exec_events::CollabToolCallItem;
use crate::exec_events::CollabToolCallStatus;
use crate::exec_events::CommandExecutionItem;
use crate::exec_events::CommandExecutionStatus as ExecCommandExecutionStatus;
use crate::exec_events::ErrorItem;
use crate::exec_events::FileChangeItem;
use crate::exec_events::FileUpdateChange;
use crate::exec_events::ItemCompletedEvent;
use crate::exec_events::ItemStartedEvent;
use crate::exec_events::ItemUpdatedEvent;
use crate::exec_events::McpToolCallItem;
use crate::exec_events::McpToolCallItemError;
use crate::exec_events::McpToolCallItemResult;
use crate::exec_events::McpToolCallStatus as ExecMcpToolCallStatus;
use crate::exec_events::PatchApplyStatus as ExecPatchApplyStatus;
use crate::exec_events::PatchChangeKind as ExecPatchChangeKind;
use crate::exec_events::ReasoningItem;
use crate::exec_events::ThreadErrorEvent;
use crate::exec_events::ThreadEvent;
use crate::exec_events::ThreadItem as ExecThreadItem;
use crate::exec_events::ThreadItemDetails;
use crate::exec_events::ThreadStartedEvent;
use crate::exec_events::TodoItem;
use crate::exec_events::TodoListItem;
use crate::exec_events::TurnCompletedEvent;
use crate::exec_events::TurnFailedEvent;
use crate::exec_events::TurnStartedEvent;
use crate::exec_events::Usage;
use crate::exec_events::WebSearchItem;

pub struct EventProcessorWithJsonOutput {
    last_message_path: Option<PathBuf>,
    next_item_id: AtomicU64,
    raw_to_exec_item_id: HashMap<String, String>,
    running_todo_list: Option<RunningTodoList>,
    last_total_token_usage: Option<ThreadTokenUsage>,
    last_critical_error: Option<ThreadErrorEvent>,
    final_message: Option<String>,
    streamed_final_message: crate::event_processor::FinalMessageSelection,
    completed_text_item_ids: HashSet<String>,
    completed_plans: HashMap<String, (String, String)>,
    output: Box<dyn Write + Send>,
    output_error: Option<std::io::Error>,
    emit_final_message_on_shutdown: bool,
    terminal_emitted: bool,
    processor_started_at_ns: Option<u64>,
    request_submitted_at_ns: Option<u64>,
    notification_received_at_ns: Option<u64>,
    observation_thread_id: Option<String>,
    observation_turn_id: Option<String>,
}

/// Additive JSONL metadata, not a new lifecycle event or a core timing mutation.
/// Emission starts before serialization/stdout write; it is NOT a flush, read, or render receipt.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientObservation<'a> {
    schema_version: u8,
    clock_domain_id: &'static str,
    thread_id: Option<&'a str>,
    turn_id: Option<&'a str>,
    processor_started_at_ns: Option<u64>,
    request_submitted_at_ns: Option<u64>,
    notification_received_at_ns: Option<u64>,
    emission_started_at_ns: Option<u64>,
}

#[derive(serde::Serialize)]
struct ObservedThreadEvent<'a> {
    #[serde(flatten)]
    event: &'a ThreadEvent,
    #[serde(rename = "clientObservation")]
    observation: ClientObservation<'a>,
}

fn observation_time_ns() -> Option<u64> {
    u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok()
}

#[derive(Debug, Clone)]
struct RunningTodoList {
    item_id: String,
    items: Vec<TodoItem>,
}

#[derive(Debug, PartialEq)]
pub struct CollectedThreadEvents {
    pub events: Vec<ThreadEvent>,
    pub status: CodexStatus,
}

impl EventProcessorWithJsonOutput {
    pub fn new(last_message_path: Option<PathBuf>) -> Self {
        Self {
            last_message_path,
            next_item_id: AtomicU64::new(0),
            raw_to_exec_item_id: HashMap::new(),
            running_todo_list: None,
            last_total_token_usage: None,
            last_critical_error: None,
            final_message: None,
            streamed_final_message: Default::default(),
            completed_text_item_ids: HashSet::new(),
            completed_plans: HashMap::new(),
            output: Box::new(std::io::stdout()),
            output_error: None,
            emit_final_message_on_shutdown: false,
            terminal_emitted: false,
            processor_started_at_ns: observation_time_ns(),
            request_submitted_at_ns: None,
            notification_received_at_ns: None,
            observation_thread_id: None,
            observation_turn_id: None,
        }
    }

    pub fn final_message(&self) -> Option<&str> {
        self.final_message.as_deref()
    }

    fn next_item_id(&self) -> String {
        format!("item_{}", self.next_item_id.fetch_add(1, Ordering::SeqCst))
    }

    fn emit(&mut self, event: ThreadEvent) {
        if self.output_error.is_some() {
            return;
        }
        // Bound telemetry to lifecycle/error records, not every streamed delta.
        let serialized = if matches!(&event, ThreadEvent::ThreadStarted(_)
            | ThreadEvent::TurnStarted(_) | ThreadEvent::TurnCompleted(_)
            | ThreadEvent::TurnFailed(_) | ThreadEvent::Error(_)) {
            serde_json::to_string(&ObservedThreadEvent {
                event: &event,
                observation: ClientObservation {
                    schema_version: 1,
                    clock_domain_id: codex_protocol::timing::process_clock_domain_id(),
                    thread_id: self.observation_thread_id.as_deref(),
                    turn_id: self.observation_turn_id.as_deref(),
                    processor_started_at_ns: self.processor_started_at_ns,
                    request_submitted_at_ns: self.request_submitted_at_ns,
                    notification_received_at_ns: self.notification_received_at_ns,
                    emission_started_at_ns: observation_time_ns(),
                },
            })
        } else {
            serde_json::to_string(&event)
        };
        let result = serialized
            .map_err(std::io::Error::other)
            .and_then(|record| writeln!(self.output, "{record}"));
        if let Err(error) = result {
            self.output_error = Some(error);
            self.final_message = None;
            self.emit_final_message_on_shutdown = false;
        }
    }

    fn usage_from_last_total(&self) -> Usage {
        let Some(usage) = self.last_total_token_usage.as_ref() else {
            return Usage::default();
        };
        Usage {
            coverage: usage.total.coverage,
            input_tokens: usage.total.input_tokens,
            cached_input_tokens: usage.total.cached_input_tokens,
            output_tokens: usage.total.output_tokens,
            reasoning_output_tokens: usage.total.reasoning_output_tokens,
        }
    }

    pub fn map_todo_items(plan: &[codex_app_server_protocol::TurnPlanStep]) -> Vec<TodoItem> {
        plan.iter()
            .map(|step| TodoItem {
                text: step.step.clone(),
                completed: step.status == codex_app_server_protocol::TurnPlanStepStatus::Completed,
            })
            .collect()
    }

    fn map_turn_error(error: codex_app_server_protocol::TurnError) -> ThreadErrorEvent {
        ThreadErrorEvent {
            message: match error.additional_details {
                Some(details) if !details.is_empty() => {
                    format!("{} ({details})", error.message)
                }
                _ => error.message,
            },
            ..Default::default()
        }
    }

    fn map_item_with_id(
        item: ThreadItem,
        make_id: impl FnOnce() -> String,
    ) -> Option<ExecThreadItem> {
        match item {
            ThreadItem::AgentMessage { text, phase, interruption, .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::AgentMessage(AgentMessageItem { text, phase, interruption }),
            }),
            ThreadItem::Plan { text, .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::Plan(crate::exec_events::PlanItem { text }),
            }),
            ThreadItem::Reasoning { summary, .. } => {
                let text = summary.join("\n");
                if text.trim().is_empty() {
                    return None;
                }
                Some(ExecThreadItem {
                    id: make_id(),
                    details: ThreadItemDetails::Reasoning(ReasoningItem { text }),
                })
            }
            ThreadItem::CommandExecution {
                id: call_id,
                output_metadata,
                stdout,
                stderr,
                command,
                aggregated_output,
                exit_code,
                status,
                parent_call_id,
                parent_cell_id,
                runtime_tool_call_id,
                execution_id,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::CommandExecution(CommandExecutionItem {
                    output_metadata,
                    // Most commands print only to stdout, so the app-server copy is
                    // byte-identical to `aggregated_output`; emit that text once.
                    stdout: stdout.filter(|stdout| {
                        stdout.as_str() != aggregated_output.as_deref().unwrap_or_default()
                    }),
                    stderr,
                    command,
                    aggregated_output: aggregated_output.unwrap_or_default(),
                    exit_code,
                    call_id: Some(call_id),
                    parent_call_id,
                    parent_cell_id,
                    runtime_tool_call_id,
                    execution_id,
                    status: match status {
                        CommandExecutionStatus::InProgress => ExecCommandExecutionStatus::InProgress,
                        CommandExecutionStatus::Completed => ExecCommandExecutionStatus::Completed,
                        CommandExecutionStatus::Failed => ExecCommandExecutionStatus::Failed,
                        CommandExecutionStatus::Declined => ExecCommandExecutionStatus::Declined,
                    },
                }),
            }),
            ThreadItem::DynamicToolCall {
                namespace: Some(namespace),
                tool,
                arguments,
                status,
                error,
                ..
            } if namespace == "codex.internal" && tool == "code_mode_cell" => {
                let call_id = arguments.get("call_id")?.as_str()?.to_string();
                let cell_id = arguments.get("cell_id")?.as_str()?.to_string();
                Some(ExecThreadItem {
                    id: make_id(),
                    details: ThreadItemDetails::CodeModeCell(CodeModeCellItem {
                        call_id,
                        cell_id,
                        status: match arguments.get("state").and_then(|value| value.as_str()) {
                            Some("yielded") => CodeModeCellStatus::Yielded,
                            Some("terminated") => CodeModeCellStatus::Terminated,
                            _ => match status {
                                DynamicToolCallStatus::InProgress => CodeModeCellStatus::InProgress,
                                DynamicToolCallStatus::Completed => CodeModeCellStatus::Completed,
                                DynamicToolCallStatus::Failed => CodeModeCellStatus::Failed,
                            },
                        },
                        error: error.unwrap_or_default(),
                    }),
                })
            }
            ThreadItem::DynamicToolCall {
                namespace: Some(namespace),
                tool,
                arguments,
                status,
                content_items,
                success,
                error,
                duration_ms,
                ..
            } if namespace == "codex.internal" && tool == "code_mode_tool_call" => {
                Some(ExecThreadItem {
                    id: make_id(),
                    details: ThreadItemDetails::CodeModeToolCall(CodeModeToolCallItem {
                        call_id: arguments.get("call_id")?.as_str()?.to_string(),
                        parent_call_id: arguments.get("parent_call_id").and_then(|v| v.as_str()).map(str::to_string),
                        parent_cell_id: arguments.get("parent_cell_id")?.as_str()?.to_string(),
                        runtime_tool_call_id: arguments.get("runtime_tool_call_id")?.as_str()?.to_string(),
                        tool: arguments.get("tool_name")?.as_str()?.to_string(),
                        status,
                        content_items,
                        success,
                        error,
                        duration_ms,
                    }),
                })
            }
            ThreadItem::FileChange {
                changes, status, effects, ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::FileChange(FileChangeItem {
                    effects,
                    changes: changes
                        .into_iter()
                        .map(|change| FileUpdateChange {
                            path: change.path,
                            kind: match change.kind {
                                PatchChangeKind::Add => ExecPatchChangeKind::Add,
                                PatchChangeKind::Delete => ExecPatchChangeKind::Delete,
                                PatchChangeKind::Update { .. } => ExecPatchChangeKind::Update,
                            },
                        })
                        .collect(),
                    status: match status {
                        PatchApplyStatus::InProgress => ExecPatchApplyStatus::InProgress,
                        PatchApplyStatus::Completed => ExecPatchApplyStatus::Completed,
                        PatchApplyStatus::Failed => ExecPatchApplyStatus::Failed,
                        PatchApplyStatus::Declined => ExecPatchApplyStatus::Declined,
                    },
                }),
            }),
            ThreadItem::McpToolCall {
                server,
                tool,
                status,
                arguments,
                result,
                error,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::McpToolCall(McpToolCallItem {
                    server,
                    tool,
                    status: match status {
                        McpToolCallStatus::InProgress => ExecMcpToolCallStatus::InProgress,
                        McpToolCallStatus::Completed => ExecMcpToolCallStatus::Completed,
                        McpToolCallStatus::Failed => ExecMcpToolCallStatus::Failed,
                    },
                    arguments,
                    result: result.map(|result| McpToolCallItemResult {
                        content: result.content,
                        meta: result.meta,
                        structured_content: result.structured_content,
                    }),
                    error: error.map(|error| McpToolCallItemError {
                        message: error.message,
                    }),
                }),
            }),
            ThreadItem::CollabAgentToolCall {
                tool,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                agents_states,
                status,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::CollabToolCall(CollabToolCallItem {
                    tool: match tool {
                        CollabAgentTool::SpawnAgent => CollabTool::SpawnAgent,
                        CollabAgentTool::SendInput => CollabTool::SendInput,
                        CollabAgentTool::ResumeAgent => CollabTool::ResumeAgent,
                        CollabAgentTool::Wait => CollabTool::Wait,
                        CollabAgentTool::CloseAgent => CollabTool::CloseAgent,
                    },
                    sender_thread_id,
                    receiver_thread_ids,
                    prompt,
                    agents_states: agents_states
                        .into_iter()
                        .map(|(thread_id, state)| {
                            (
                                thread_id,
                                CollabAgentState {
                                    stop_cause: state.stop_cause,
                                    status: match state.status {
                                        codex_app_server_protocol::CollabAgentStatus::PendingInit => {
                                            CollabAgentStatus::PendingInit
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Running => {
                                            CollabAgentStatus::Running
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Interrupted => {
                                            CollabAgentStatus::Interrupted
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Completed => {
                                            CollabAgentStatus::Completed
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Errored => {
                                            CollabAgentStatus::Errored
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Shutdown => {
                                            CollabAgentStatus::Shutdown
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::NotFound => {
                                            CollabAgentStatus::NotFound
                                        }
                                    },
                                    message: state.message,
                                    surfaced_result: state.surfaced_result,
                                    last_agent_message: state.last_agent_message,
                                },
                            )
                        })
                        .collect(),
                    status: match status {
                        CollabAgentToolCallStatus::InProgress => CollabToolCallStatus::InProgress,
                        CollabAgentToolCallStatus::Completed => CollabToolCallStatus::Completed,
                        CollabAgentToolCallStatus::Failed => CollabToolCallStatus::Failed,
                    },
                }),
            }),
            ThreadItem::WebSearch(item) => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::WebSearch(WebSearchItem {
                    call_id: item.id,
                    query: item.query,
                    status: item.status,
                    error: item.error,
                    action: match item.action {
                        Some(AppServerWebSearchAction::Search { query, queries }) => {
                            WebSearchAction::Search { query, queries }
                        }
                        Some(AppServerWebSearchAction::OpenPage { url }) => {
                            WebSearchAction::OpenPage { url }
                        }
                        Some(AppServerWebSearchAction::FindInPage { url, pattern }) => {
                            WebSearchAction::FindInPage { url, pattern }
                        }
                        Some(AppServerWebSearchAction::Other) => WebSearchAction::Other,
                        None => WebSearchAction::Other,
                    },
                }),
            }),
            ThreadItem::ContextCompaction { .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::ContextCompaction {},
            }),
            _ => None,
        }
    }

    fn started_item_id(&mut self, raw_id: &str) -> String {
        if let Some(existing) = self.raw_to_exec_item_id.get(raw_id) {
            return existing.clone();
        }
        let exec_id = self.next_item_id();
        self.raw_to_exec_item_id
            .insert(raw_id.to_string(), exec_id.clone());
        exec_id
    }

    fn completed_item_id(&mut self, raw_id: &str) -> String {
        self.raw_to_exec_item_id
            .remove(raw_id)
            .unwrap_or_else(|| self.next_item_id())
    }

    fn map_started_item(&mut self, item: ThreadItem) -> Option<ExecThreadItem> {
        match item {
            ThreadItem::Plan { .. } | ThreadItem::Reasoning { .. } => None,
            other => {
                let raw_id = other.id().to_string();
                Self::map_item_with_id(other, || self.started_item_id(&raw_id))
            }
        }
    }

    fn map_completed_item_mut(&mut self, item: ThreadItem) -> Option<ExecThreadItem> {
        if crate::event_processor::item_is_in_progress(&item) {
            let raw_id = item.id().to_string();
            return Self::map_item_with_id(item, || self.started_item_id(&raw_id));
        }
        match &item {
            ThreadItem::Reasoning { .. } => {
                Self::map_item_with_id(item, || self.next_item_id())
            }
            other => {
                let raw_id = other.id().to_string();
                Self::map_item_with_id(item, || self.completed_item_id(&raw_id))
            }
        }
    }

    fn completed_plan_event(&mut self, item: &ThreadItem) -> Option<ThreadEvent> {
        let ThreadItem::Plan { id, text } = item else {
            return None;
        };
        // A sampling retry uses the same logical plan ID. Replace a partial
        // completion, but do not emit identical live and recovered completions.
        let previous = self.completed_plans.get(id);
        if previous.map_or(text.is_empty(), |(_, old_text)| old_text == text) {
            return None;
        }
        let updated = previous.is_some();
        let exec_id = previous
            .map(|(exec_id, _)| exec_id.clone())
            .unwrap_or_else(|| self.next_item_id());
        let item = Self::map_item_with_id(item.clone(), || exec_id.clone())?;
        self.completed_plans
            .insert(id.clone(), (exec_id, text.clone()));
        Some(if updated {
            ThreadEvent::ItemUpdated(ItemUpdatedEvent { item })
        } else {
            ThreadEvent::ItemCompleted(ItemCompletedEvent { item })
        })
    }

    fn reconcile_unfinished_started_items(
        &mut self,
        turn_items: &[ThreadItem],
    ) -> Vec<ThreadEvent> {
        if self.raw_to_exec_item_id.is_empty() {
            return Vec::new();
        }
        turn_items
            .iter()
            .filter_map(|item| {
                let raw_id = item.id().to_string();
                let exec_id = self.raw_to_exec_item_id.get(&raw_id)?.clone();
                let in_progress = crate::event_processor::item_is_in_progress(item);
                let item = Self::map_item_with_id(item.clone(), || exec_id)?;
                if in_progress {
                    // A terminal turn does not prove its background work has finished.
                    Some(ThreadEvent::ItemUpdated(ItemUpdatedEvent { item }))
                } else {
                    self.raw_to_exec_item_id.remove(&raw_id);
                    if matches!(
                        &item.details,
                        ThreadItemDetails::AgentMessage(_) | ThreadItemDetails::Plan(_)
                    ) {
                        self.completed_text_item_ids.insert(raw_id);
                    }
                    Some(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }))
                }
            })
            .collect()
    }

    pub fn thread_started_event(session_configured: &SessionConfiguredEvent) -> ThreadEvent {
        ThreadEvent::ThreadStarted(ThreadStartedEvent {
            thread_id: session_configured.thread_id.to_string(),
        })
    }

    pub fn collect_warning(&mut self, message: String) -> CollectedThreadEvents {
        CollectedThreadEvents {
            events: vec![ThreadEvent::ItemCompleted(ItemCompletedEvent {
                item: ExecThreadItem {
                    id: self.next_item_id(),
                    details: ThreadItemDetails::Error(ErrorItem { message }),
                },
            })],
            status: CodexStatus::Running,
        }
    }

    pub fn collect_event_stream_error(&mut self, message: String) -> Vec<ThreadEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        self.terminal_emitted = true;
        self.final_message = None;
        self.emit_final_message_on_shutdown = false;
        let mut events = Vec::new();
        if let Some(running) = self.running_todo_list.take() {
            events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                item: ExecThreadItem {
                    id: running.item_id,
                    details: ThreadItemDetails::TodoList(TodoListItem {
                        items: running.items,
                    }),
                },
            }));
        }
        let error = ThreadErrorEvent {
            message,
            ..Default::default()
        };
        self.last_critical_error = Some(error.clone());
        events.push(ThreadEvent::Error(error.clone()));
        events.push(ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
            error,
            disposition: crate::exec_events::TurnFailureDisposition::TransportLost,
            usage: self
                .last_total_token_usage
                .as_ref()
                .map(|_| self.usage_from_last_total()),
            timing: None,
        })));
        events
    }

    pub fn collect_thread_events(
        &mut self,
        notification: ServerNotification,
    ) -> CollectedThreadEvents {
        let mut events = Vec::new();
        let status = match notification {
            ServerNotification::ConfigWarning(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem { message }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::Warning(notification) => {
                let warning = self.collect_warning(notification.message);
                events.extend(warning.events);
                warning.status
            }
            ServerNotification::Error(notification) => {
                let error = Self::map_turn_error(notification.error);
                if notification.will_retry {
                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: self.next_item_id(),
                            details: ThreadItemDetails::Error(ErrorItem {
                                message: error.message,
                            }),
                        },
                    }));
                } else {
                    self.last_critical_error = Some(error.clone());
                    events.push(ThreadEvent::Error(error));
                }
                CodexStatus::Running
            }
            ServerNotification::DeprecationNotice(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem { message }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::HookStarted(_) | ServerNotification::HookCompleted(_) => {
                CodexStatus::Running
            }
            ServerNotification::ItemStarted(notification) => {
                if self.completed_text_item_ids.contains(notification.item.id()) {
                    return CollectedThreadEvents {
                        events,
                        status: CodexStatus::Running,
                    };
                }
                let already_started = self
                    .raw_to_exec_item_id
                    .contains_key(notification.item.id());
                if let Some(item) = self.map_started_item(notification.item) {
                    if already_started {
                        events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent { item }));
                    } else {
                        events.push(ThreadEvent::ItemStarted(ItemStartedEvent { item }));
                    }
                }
                CodexStatus::Running
            }
            ServerNotification::ItemCompleted(notification) => {
                if matches!(&notification.item, ThreadItem::Plan { .. }) {
                    if let Some(event) = self.completed_plan_event(&notification.item) {
                        self.streamed_final_message.observe(&notification.item);
                        self.final_message = self.streamed_final_message.message();
                        events.push(event);
                    }
                    return CollectedThreadEvents {
                        events,
                        status: CodexStatus::Running,
                    };
                }
                if matches!(&notification.item, ThreadItem::AgentMessage { .. })
                    && !self
                        .completed_text_item_ids
                        .insert(notification.item.id().to_string())
                {
                    return CollectedThreadEvents {
                        events,
                        status: CodexStatus::Running,
                    };
                }
                self.streamed_final_message.observe(&notification.item);
                let in_progress = crate::event_processor::item_is_in_progress(&notification.item);
                if let Some(item) = self.map_completed_item_mut(notification.item) {
                    if matches!(
                        &item.details,
                        ThreadItemDetails::AgentMessage(_) | ThreadItemDetails::Plan(_)
                    ) {
                        self.final_message = self.streamed_final_message.message();
                    }
                    if in_progress {
                        events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent { item }));
                    } else {
                        events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
                    }
                }
                CodexStatus::Running
            }
            ServerNotification::AgentMessageDelta(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (delta, truncated) = bounded_progress_text(notification.delta);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::AgentMessage {
                                delta,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (delta, truncated) = bounded_progress_text(notification.delta);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::CommandOutput {
                                delta,
                                stream: notification.stream,
                                decoding_lossy: notification.decoding_lossy,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::McpToolCallProgress(notification) => {
                if let Some(item_id) = self.raw_to_exec_item_id.get(&notification.item_id) {
                    let (message, truncated) = bounded_progress_text(notification.message);
                    events.push(ThreadEvent::ItemProgress(
                        crate::exec_events::ItemProgressEvent {
                            item_id: item_id.clone(),
                            call_id: notification.item_id,
                            progress: crate::exec_events::ItemProgress::Mcp {
                                message,
                                progress: notification.progress,
                                total: notification.total,
                                truncated,
                            },
                        },
                    ));
                }
                CodexStatus::Running
            }
            ServerNotification::ModelRerouted(notification) => {
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem {
                            message: format!(
                                "model rerouted: {} -> {} ({:?})",
                                notification.from_model, notification.to_model, notification.reason
                            ),
                        }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::ModelVerification(_) => CodexStatus::Running,
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                self.last_total_token_usage = Some(notification.token_usage);
                CodexStatus::Running
            }
            ServerNotification::TurnCompleted(notification) => {
                if let Some(running) = self.running_todo_list.take() {
                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: running.item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem {
                                items: running.items,
                            }),
                        },
                    }));
                }
                events.extend(self.reconcile_unfinished_started_items(&notification.turn.items));
                if self.terminal_emitted {
                    return CollectedThreadEvents {
                        events,
                        status: CodexStatus::InitiateShutdown,
                    };
                }
                if notification.turn.status != TurnStatus::InProgress {
                    self.terminal_emitted = true;
                }
                let authoritative =
                    crate::event_processor::authoritative_final_message(&notification)
                        .map(|message| message.map(str::to_string));
                let timing = notification.timing.or(notification.turn.timing);
                match notification.turn.status {
                    TurnStatus::Completed => {
                        if notification.surfaced_result.is_some()
                            || notification.turn.surfaced_result.is_some()
                        {
                            self.final_message = authoritative.flatten();
                        } else {
                            for item in &notification.turn.items {
                                self.streamed_final_message.observe(item);
                            }
                            self.final_message = authoritative
                                .unwrap_or_else(|| self.streamed_final_message.message());
                            if let Some(item) = notification
                                .turn
                                .items
                                .iter()
                                .rev()
                                .find(|item| matches!(item, ThreadItem::AgentMessage { text, phase, .. }
                                    if matches!(phase, None | Some(codex_protocol::models::MessagePhase::FinalAnswer))
                                        && Some(text) == self.final_message.as_ref()))
                                .or_else(|| notification.turn.items.iter().rev()
                                    .find(|item| matches!(item, ThreadItem::Plan { text, .. }
                                        if Some(text) == self.final_message.as_ref())))
                            {
                                if matches!(item, ThreadItem::Plan { .. }) {
                                    events.extend(self.completed_plan_event(item));
                                } else if self.completed_text_item_ids.insert(item.id().to_string())
                                    && let Some(item) = Self::map_item_with_id(item.clone(), || self.next_item_id())
                                {
                                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
                                }
                            }
                        }
                        self.emit_final_message_on_shutdown = true;
                        events.push(ThreadEvent::TurnCompleted(Box::new(TurnCompletedEvent {
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            surfaced_result: notification
                                .surfaced_result
                                .or(notification.turn.surfaced_result),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Failed => {
                        self.final_message = None;
                        self.emit_final_message_on_shutdown = false;
                        let error = notification
                            .turn
                            .error
                            .map(Self::map_turn_error)
                            .or_else(|| self.last_critical_error.clone())
                            .unwrap_or_else(|| ThreadErrorEvent {
                                message: "turn failed".to_string(),
                                ..Default::default()
                            });
                        events.push(ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
                            error,
                            disposition: crate::exec_events::TurnFailureDisposition::Failed,
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Interrupted => {
                        self.final_message = None;
                        self.emit_final_message_on_shutdown = false;
                        let error = notification
                            .turn
                            .error
                            .map(Self::map_turn_error)
                            .or_else(|| self.last_critical_error.clone())
                            .unwrap_or_else(|| ThreadErrorEvent {
                                message: "turn interrupted".to_string(),
                                ..Default::default()
                            });
                        events.push(ThreadEvent::TurnFailed(Box::new(TurnFailedEvent {
                            error,
                            disposition: crate::exec_events::TurnFailureDisposition::Interrupted,
                            usage: self
                                .last_total_token_usage
                                .as_ref()
                                .map(|_| self.usage_from_last_total()),
                            timing,
                        })));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::InProgress => CodexStatus::Running,
                }
            }
            ServerNotification::TurnDiffUpdated(_) => CodexStatus::Running,
            ServerNotification::TurnPlanUpdated(notification) => {
                let items = Self::map_todo_items(&notification.plan);
                if let Some(running) = self.running_todo_list.as_mut() {
                    running.items = items.clone();
                    let item_id = running.item_id.clone();
                    events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                } else {
                    let item_id = self.next_item_id();
                    self.running_todo_list = Some(RunningTodoList {
                        item_id: item_id.clone(),
                        items: items.clone(),
                    });
                    events.push(ThreadEvent::ItemStarted(ItemStartedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                }
                CodexStatus::Running
            }
            ServerNotification::TurnStarted(_) => {
                self.terminal_emitted = false;
                self.last_critical_error = None;
                self.streamed_final_message = Default::default();
                self.final_message = None;
                events.push(ThreadEvent::TurnStarted(TurnStartedEvent {}));
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        };

        CollectedThreadEvents { events, status }
    }
}

impl EventProcessor for EventProcessorWithJsonOutput {
    fn record_turn_submission(&mut self) {
        self.request_submitted_at_ns = observation_time_ns();
        self.notification_received_at_ns = None;
        self.observation_turn_id = None;
    }

    fn record_server_notification_received(&mut self) {
        self.notification_received_at_ns = observation_time_ns();
    }

    fn take_output_error(&mut self) -> Option<std::io::Error> {
        self.output_error.take()
    }

    fn print_config_summary(
        &mut self,
        _: &Config,
        _: &str,
        session_configured: &SessionConfiguredEvent,
    ) {
        self.observation_thread_id = Some(session_configured.thread_id.to_string());
        self.emit(Self::thread_started_event(session_configured));
    }

    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus {
        match &notification {
            ServerNotification::TurnStarted(payload) => {
                self.observation_thread_id = Some(payload.thread_id.clone());
                self.observation_turn_id = Some(payload.turn.id.clone());
            }
            ServerNotification::TurnCompleted(payload) => {
                self.observation_thread_id = Some(payload.thread_id.clone());
                self.observation_turn_id = Some(payload.turn.id.clone());
            }
            _ => {}
        }
        let collected = self.collect_thread_events(notification);
        for event in collected.events {
            self.emit(event);
        }
        if self.output_error.is_some() {
            // A failed stdout delivery stays authoritative: a later turn
            // completion must not re-arm the last message from undelivered items.
            self.final_message = None;
            self.emit_final_message_on_shutdown = false;
        }
        collected.status
    }

    fn process_warning(&mut self, message: String) -> CodexStatus {
        self.notification_received_at_ns = None;
        let collected = self.collect_warning(message);
        for event in collected.events {
            self.emit(event);
        }
        collected.status
    }

    fn process_event_stream_error(&mut self, message: String) {
        self.notification_received_at_ns = None;
        for event in self.collect_event_stream_error(message) {
            self.emit(event);
        }
    }

    fn print_final_output(
        &mut self,
        output: Option<codex_file_system::BoundOutput>,
    ) -> std::io::Result<()> {
        if let Some(error) = self.take_output_error() {
            return Err(error);
        }
        if self.emit_final_message_on_shutdown
            && let (Some(path), Some(output)) = (self.last_message_path.as_deref(), output)
        {
            handle_last_message(self.final_message.as_deref(), path, output)?;
        }
        Ok(())
    }

    fn process_invocation_error(&mut self, message: String) {
        self.notification_received_at_ns = None;
        self.emit(ThreadEvent::Error(ThreadErrorEvent {
            message,
            code: Some("session_persistence_unconfirmed".to_string()),
            phase: Some("finalization".to_string()),
        }));
    }
}

