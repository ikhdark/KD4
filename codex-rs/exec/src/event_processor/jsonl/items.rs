//! Map protocol items to JSONL records and preserve their identities across replay.

use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::WebSearchAction as AppServerWebSearchAction;

use super::EventProcessorWithJsonOutput;
use super::SettledItem;
use crate::event_processor::EvidenceDigest;
use crate::event_processor::can_track_output_item;
use crate::event_processor::final_message_candidate;
use crate::event_processor::item_is_in_progress;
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
use crate::exec_events::ThreadEvent;
use crate::exec_events::ThreadItem as ExecThreadItem;
use crate::exec_events::ThreadItemDetails;
use crate::exec_events::WebSearchAction;
use crate::exec_events::WebSearchItem;

impl EventProcessorWithJsonOutput {
    fn map_item_with_id(
        item: ThreadItem,
        make_id: impl FnOnce() -> String,
    ) -> Option<ExecThreadItem> {
        match item {
            ThreadItem::AgentMessage { text, phase, interruption, .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::AgentMessage(AgentMessageItem { text, phase, interruption }),
            }),
            ThreadItem::OmittedTool { .. } => None,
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
                                DynamicToolCallStatus::Cancelled => CodeModeCellStatus::Cancelled,
                                DynamicToolCallStatus::Unknown => CodeModeCellStatus::Unknown,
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
            ThreadItem::ContextCompaction { status, .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::ContextCompaction { status },
            }),
            _ => None,
        }
    }

    fn can_track(&mut self, id: &str) -> bool {
        if can_track_output_item(id, self.raw_to_exec_item_id.len() + self.settled_items.len()) {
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

    pub(super) fn map_started_item(&mut self, item: ThreadItem) -> Option<ExecThreadItem> {
        match item {
            ThreadItem::Reasoning { .. } => None,
            other => {
                let raw_id = other.id().to_owned();
                Self::map_item_with_id(other, || self.started_item_id(&raw_id))
            }
        }
    }

    pub(super) fn completion_event(
        &mut self,
        item: ThreadItem,
        recovered: bool,
        accepted_receipt_item: bool,
    ) -> Option<ThreadEvent> {
        if matches!(&item, ThreadItem::OmittedTool { .. }) {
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
        // A replay without an accepted receipt cannot replace a finalized message.
        if previous.is_some()
            && matches!(&item, ThreadItem::AgentMessage { .. })
            && (!recovered || !accepted_receipt_item)
        {
            return None;
        }
        let selected = !recovered && final_message_candidate(&item).is_some();
        if selected {
            self.streamed_final_message.observe(&item);
        }
        let mut item = Self::map_item_with_id(item, String::new)?;
        let digest = EvidenceDigest::of_record(&item.details);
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
}
