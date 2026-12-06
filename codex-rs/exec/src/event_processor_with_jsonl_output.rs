use std::collections::HashMap;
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
use crate::event_processor::EvidenceDigest;
use crate::event_processor::FallibleStderr;
use crate::event_processor::authoritative_final_message;
use crate::event_processor::final_message_candidate;
use crate::event_processor::item_is_in_progress;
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
    settled_items: HashMap<String, SettledItem>,
    tracking_limit_reached: bool,
    tracking_limit_reported: bool,
    record_buffer: Vec<u8>,
    stderr: FallibleStderr,
    output: Box<dyn Write + Send>,
    output_error: Option<std::io::Error>,
    stdout_failed: bool,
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

struct SettledItem {
    exec_id: String,
    digest: Option<[u8; 32]>,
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
            settled_items: HashMap::new(),
            tracking_limit_reached: false,
            tracking_limit_reported: false,
            record_buffer: Vec::new(),
            stderr: FallibleStderr::default(),
            output: Box::new(std::io::stdout()),
            output_error: None,
            stdout_failed: false,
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
        self.final_message
            .as_deref()
            .or_else(|| self.streamed_final_message.message())
    }

    fn next_item_id(&self) -> String {
        format!("item_{}", self.next_item_id.fetch_add(1, Ordering::SeqCst))
    }

    fn emit(&mut self, event: ThreadEvent) {
        if self.stdout_failed || self.stderr.cancelled() {
            return;
        }
        // Bound telemetry to lifecycle/error records, not every streamed delta.
        self.record_buffer.clear();
        let serialized = if matches!(&event, ThreadEvent::ThreadStarted(_)
            | ThreadEvent::TurnStarted(_) | ThreadEvent::TurnCompleted(_)
            | ThreadEvent::TurnFailed(_) | ThreadEvent::Error(_)) {
            serde_json::to_writer(&mut self.record_buffer, &ObservedThreadEvent {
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
            serde_json::to_writer(&mut self.record_buffer, &event)
        };
        let result = serialized
            .map_err(std::io::Error::other)
            .and_then(|()| {
                self.record_buffer.push(b'\n');
                self.output.write_all(&self.record_buffer)
            });
        if self.record_buffer.capacity() > 256 * 1024 {
            self.record_buffer = Vec::new();
        }
        if let Err(error) = result {
            self.stdout_failed = true;
            self.output_error = Some(error);
            self.final_message = None;
            self.streamed_final_message = Default::default();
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

    fn can_track(&mut self, id: &str) -> bool {
        if id.len() <= 512 && self.raw_to_exec_item_id.len() + self.settled_items.len() < 32_768 {
            true
        } else {
            self.tracking_limit_reached = true;
            false
        }
    }

    fn untracked_item_id(raw_id: &str) -> String {
        use std::fmt::Write;
        let mut id = String::from("item_untracked_");
        for byte in EvidenceDigest::of_text(raw_id) {
            let _ = write!(id, "{byte:02x}");
        }
        id
    }

    fn started_item_id(&mut self, raw_id: &str) -> String {
        if let Some(existing) = self.raw_to_exec_item_id.get(raw_id) {
            return existing.clone();
        }
        if !self.can_track(raw_id) {
            return Self::untracked_item_id(raw_id);
        }
        let exec_id = self.next_item_id();
        self.raw_to_exec_item_id
            .insert(raw_id.to_owned(), exec_id.clone());
        exec_id
    }

    fn map_started_item(&mut self, item: ThreadItem) -> Option<ExecThreadItem> {
        match item {
            ThreadItem::Plan { .. } | ThreadItem::Reasoning { .. } => None,
            other => {
                let raw_id = other.id().to_owned();
                Self::map_item_with_id(other, || self.started_item_id(&raw_id))
            }
        }
    }

    fn completion_event(
        &mut self,
        item: ThreadItem,
        recovered: bool,
        accepted_receipt_item: bool,
    ) -> Option<ThreadEvent> {
        if matches!(&item, ThreadItem::Plan { text, .. } if text.is_empty()) {
            return None;
        }
        let raw_id = item.id().to_owned();
        let previous = self.settled_items.get(&raw_id);
        if item_is_in_progress(&item) {
            if previous.is_some() {
                return None; // stale nonterminal snapshot cannot reopen an item
            }
            let known = self.raw_to_exec_item_id.contains_key(&raw_id);
            let item = Self::map_item_with_id(item, || self.started_item_id(&raw_id))?;
            return Some(if recovered && !known {
                ThreadEvent::ItemStarted(ItemStartedEvent { item })
            } else {
                ThreadEvent::ItemUpdated(ItemUpdatedEvent { item })
            });
        }
        let text_like = matches!(&item, ThreadItem::Plan { .. } | ThreadItem::AgentMessage { .. });
        // Core retries can revise a plan in place. A history snapshot cannot
        // roll back an observed revision unless the accepted receipt names it.
        // Agent messages are otherwise immutable once finalized.
        if previous.is_some()
            && ((recovered && text_like && !accepted_receipt_item)
                || (!recovered && matches!(&item, ThreadItem::AgentMessage { .. })))
        {
            return None;
        }
        // Check unchanged plan replays before they can reclaim equal rank
        // from a later plan under a different logical ID.
        let plan_digest = match &item {
            ThreadItem::Plan { text, .. } => Some(EvidenceDigest::of_text(text)),
            _ => None,
        };
        if plan_digest.is_some() && previous.is_some_and(|old| old.digest == plan_digest) {
            return None;
        }
        let selected = !recovered && final_message_candidate(&item).is_some();
        if selected {
            self.streamed_final_message.observe(&item);
        }
        let mut item = Self::map_item_with_id(item, String::new)?;
        let digest = plan_digest.or_else(|| EvidenceDigest::of_record(&item.details));
        let updated = previous.is_some();
        if let Some(previous) = previous {
            if digest.is_some() && digest == previous.digest {
                return None;
            }
            item.id = previous.exec_id.clone();
        } else if let Some(started) = self.raw_to_exec_item_id.remove(&raw_id) {
            item.id = started;
        } else if self.can_track(&raw_id) {
            item.id = self.next_item_id();
        } else {
            item.id = Self::untracked_item_id(&raw_id);
        }
        if updated || !item.id.starts_with("item_untracked_") {
            self.settled_items.insert(raw_id, SettledItem { exec_id: item.id.clone(), digest });
        }
        Some(if updated {
            ThreadEvent::ItemUpdated(ItemUpdatedEvent { item })
        } else {
            ThreadEvent::ItemCompleted(ItemCompletedEvent { item })
        })
    }

    fn tracking_warning(&mut self) -> Option<ThreadEvent> {
        if !self.tracking_limit_reached || self.tracking_limit_reported {
            return None;
        }
        self.tracking_limit_reported = true;
        // Tracking bounds do not fail the turn; publish the same item shape
        // used by other warnings instead of the fatal stream error envelope.
        Some(self.warning_event(
            "item tracking limit reached; untracked items have stable IDs but may repeat during recovery".to_owned(),
        ))
    }

    pub fn thread_started_event(session_configured: &SessionConfiguredEvent) -> ThreadEvent {
        ThreadEvent::ThreadStarted(ThreadStartedEvent {
            thread_id: session_configured.thread_id.to_string(),
        })
    }

    pub fn collect_warning(&mut self, message: String) -> CollectedThreadEvents {
        CollectedThreadEvents {
            events: vec![self.warning_event(message)],
            status: CodexStatus::Running,
        }
    }

    fn warning_event(&self, message: String) -> ThreadEvent {
        ThreadEvent::ItemCompleted(ItemCompletedEvent {
            item: ExecThreadItem {
                id: self.next_item_id(),
                details: ThreadItemDetails::Error(ErrorItem { message }),
            },
        })
    }

    pub fn collect_event_stream_error(&mut self, message: String) -> Vec<ThreadEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        self.terminal_emitted = true;
        self.final_message = None;
        self.streamed_final_message = Default::default();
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
        let status = self.visit_thread_events(notification, |_, event| events.push(event));
        CollectedThreadEvents { events, status }
    }

    fn visit_thread_events(
        &mut self,
        notification: ServerNotification,
        mut emit: impl FnMut(&mut Self, ThreadEvent),
    ) -> CodexStatus {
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
                if self.settled_items.contains_key(notification.item.id()) {
                    return CodexStatus::Running;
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
                events.extend(self.completion_event(notification.item, false, false));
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
                if self.terminal_emitted {
                    return CodexStatus::InitiateShutdown;
                }
                if let Some(running) = self.running_todo_list.take() {
                    emit(self, ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: running.item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem {
                                items: running.items,
                            }),
                        },
                    }));
                }
                if notification.turn.status != TurnStatus::InProgress {
                    self.terminal_emitted = true;
                }
                let authoritative = authoritative_final_message(&notification);
                let timing = notification.timing.as_ref().or(notification.turn.timing.as_ref());
                let receipt_item = timing
                    .and_then(|timing| timing.final_answer.as_ref())
                    .and_then(|answer| answer.message.as_ref());
                let mut accepted = None;
                if notification.turn.status == TurnStatus::Completed {
                    if let Some(message) = authoritative {
                        if let Some(receipt) = receipt_item
                            && message == Some(receipt.text.as_str())
                        {
                            accepted = notification.turn.items.iter().rposition(|item| {
                                item.id() == receipt.item_id
                                    && final_message_candidate(item)
                                        .is_some_and(|(text, _)| text == receipt.text)
                            });
                        }
                        self.final_message = self.streamed_final_message.accept_receipt(message);
                    } else {
                        for item in &notification.turn.items {
                            if !self.settled_items.contains_key(item.id())
                                || self.streamed_final_message.matches(item)
                            {
                                self.streamed_final_message.observe(item);
                            }
                        }
                        accepted = notification.turn.items.iter().rposition(|item| {
                            self.streamed_final_message.matches(item)
                        });
                        self.final_message = self.streamed_final_message.take_message();
                    }
                }
                for (index, item) in notification.turn.items.into_iter().enumerate() {
                    if self.stderr.cancelled() {
                        return CodexStatus::InitiateShutdown;
                    }
                    let accepted_item = accepted == Some(index);
                    // Do not guess which unseen assistant message was accepted
                    // from text alone. Reconcile visible starts independently.
                    if matches!(&item, ThreadItem::AgentMessage { .. })
                        && !accepted_item
                        && !self.raw_to_exec_item_id.contains_key(item.id())
                    {
                        continue;
                    }
                    if let Some(event) = self.completion_event(item, true, accepted_item && receipt_item.is_some()) {
                        emit(self, event);
                    }
                    if self.stdout_failed {
                        return CodexStatus::InitiateShutdown;
                    }
                }
                if let Some(warning) = self.tracking_warning() {
                    emit(self, warning);
                }
                let timing = notification.timing.or(notification.turn.timing);
                match notification.turn.status {
                    TurnStatus::Completed => {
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
                        self.streamed_final_message = Default::default();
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
                        self.streamed_final_message = Default::default();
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
                self.emit_final_message_on_shutdown = false;
                self.raw_to_exec_item_id.clear();
                self.settled_items.clear();
                self.tracking_limit_reached = false;
                self.tracking_limit_reported = false;
                self.last_total_token_usage = None;
                self.running_todo_list = None;
                events.push(ThreadEvent::TurnStarted(TurnStartedEvent {}));
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        };

        for event in events {
            emit(self, event);
        }
        if let Some(warning) = self.tracking_warning() {
            emit(self, warning);
        }
        status
    }
}

impl EventProcessor for EventProcessorWithJsonOutput {
    fn set_output_cancellation(&mut self, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.stderr.set_cancellation(cancelled);
    }

    fn has_streamed_final_message(&self) -> bool {
        self.streamed_final_message.message().is_some()
    }

    fn record_turn_submission(&mut self) {
        self.request_submitted_at_ns = observation_time_ns();
        self.notification_received_at_ns = None;
        self.observation_turn_id = None;
    }

    fn record_server_notification_received(&mut self, at_ns: Option<u64>) {
        self.notification_received_at_ns = at_ns;
    }

    fn take_output_error(&mut self) -> Option<std::io::Error> {
        self.output_error.take().or_else(|| self.stderr.take_error())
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
        let status = self.visit_thread_events(notification, Self::emit);
        if self.stdout_failed {
            // A failed stdout delivery stays authoritative: a later turn
            // completion must not re-arm the last message from undelivered items.
            self.final_message = None;
            self.emit_final_message_on_shutdown = false;
        }
        status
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
            if handle_last_message(self.final_message.as_deref(), path, output)? {
                self.stderr.write(format_args!(
                    "Warning: no last agent message; wrote empty content to {}\n",
                    path.display()
                ));
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::ItemStartedNotification;
    use codex_app_server_protocol::Turn;
    use codex_app_server_protocol::TurnCompletedNotification;

    #[test]
    fn item_tracking_limit_emits_warning_and_allows_successful_completion() {
        let mut processor = EventProcessorWithJsonOutput::new(None);
        let start = |id| {
            ServerNotification::ItemStarted(ItemStartedNotification {
                item: ThreadItem::AgentMessage {
                    id,
                    text: "message".to_string(),
                    phase: None,
                    interruption: None,
                },
                thread_id: "thread".to_string(),
                turn_id: "turn".to_string(),
                started_at_ms: 1,
            })
        };
        let first = processor.collect_thread_events(start("a".repeat(513)));
        assert_eq!(first.status, CodexStatus::Running);
        assert_eq!(first.events.len(), 2);
        assert!(matches!(first.events[0], ThreadEvent::ItemStarted(_)));
        let warning = serde_json::to_value(&first.events[1]).unwrap();
        assert_eq!(warning["type"], "item.completed");
        assert_eq!(warning["item"]["type"], "error");
        assert!(
            warning["item"]["message"]
                .as_str()
                .unwrap()
                .starts_with("item tracking limit reached")
        );

        let second = processor.collect_thread_events(start("b".repeat(513)));
        assert_eq!(second.status, CodexStatus::Running);
        assert!(matches!(second.events.as_slice(), [ThreadEvent::ItemStarted(_)]));

        let end = processor.collect_thread_events(ServerNotification::TurnCompleted(
            TurnCompletedNotification {
                thread_id: "thread".to_string(),
                turn: Turn {
                    id: "turn".to_string(),
                    items: Vec::new(),
                    items_view: Default::default(),
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    timing: None,
                    surfaced_result: None,
                },
                timing: None,
                surfaced_result: None,
            },
        ));
        assert_eq!(end.status, CodexStatus::InitiateShutdown);
        assert!(matches!(end.events.as_slice(), [ThreadEvent::TurnCompleted(_)]));
    }
}
