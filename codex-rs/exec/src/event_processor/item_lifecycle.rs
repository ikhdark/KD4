//! Owns classifying a thread item as running or settled.

use codex_app_server_protocol_types::DynamicToolCallStatus;
use codex_app_server_protocol_types::ThreadItem;

use crate::exec_events::CodeModeCellStatus;

pub(super) fn is_code_mode_cell(namespace: Option<&str>, tool: &str) -> bool {
    namespace == Some("codex.internal") && tool == "code_mode_cell"
}

impl CodeModeCellStatus {
    // Explicit yield and termination refine the generic dynamic-call status.
    // Missing or unrecognized state must still use the server's typed status.
    pub(super) fn from_call(arguments: &serde_json::Value, status: &DynamicToolCallStatus) -> Self {
        match arguments.get("state").and_then(serde_json::Value::as_str) {
            Some("yielded") => Self::Yielded,
            Some("terminated") => Self::Terminated,
            _ => match status {
                DynamicToolCallStatus::InProgress => Self::InProgress,
                DynamicToolCallStatus::Completed => Self::Completed,
                DynamicToolCallStatus::Failed => Self::Failed,
                DynamicToolCallStatus::Cancelled => Self::Cancelled,
                DynamicToolCallStatus::Unknown => Self::Unknown,
            },
        }
    }
}

pub(crate) enum ItemLifecycle {
    Pending,
    Yielded,
    Settled,
}

pub(crate) fn item_is_in_progress(item: &ThreadItem) -> bool {
    !matches!(item_lifecycle(item), ItemLifecycle::Settled)
}

pub(crate) fn item_lifecycle(item: &ThreadItem) -> ItemLifecycle {
    use codex_app_server_protocol_types::CollabAgentToolCallStatus;
    use codex_app_server_protocol_types::CommandExecutionStatus;
    use codex_app_server_protocol_types::McpToolCallStatus;
    use codex_app_server_protocol_types::PatchApplyStatus;

    let pending = match item {
        ThreadItem::CommandExecution { status, .. } => {
            *status == CommandExecutionStatus::InProgress
        }
        ThreadItem::FileChange { status, .. } => *status == PatchApplyStatus::InProgress,
        ThreadItem::McpToolCall { status, .. } => *status == McpToolCallStatus::InProgress,
        ThreadItem::ContextCompaction { status, .. } => {
            *status == codex_app_server_protocol_types::ContextCompactionStatus::InProgress
        }
        ThreadItem::WebSearch(item) => item.is_in_progress(),
        ThreadItem::CollabAgentToolCall { status, .. } => {
            *status == CollabAgentToolCallStatus::InProgress
        }
        ThreadItem::DynamicToolCall {
            namespace,
            tool,
            arguments,
            status,
            ..
        } => {
            if is_code_mode_cell(namespace.as_deref(), tool) {
                return match CodeModeCellStatus::from_call(arguments, status) {
                    CodeModeCellStatus::Yielded => ItemLifecycle::Yielded,
                    CodeModeCellStatus::InProgress => ItemLifecycle::Pending,
                    CodeModeCellStatus::Completed
                    | CodeModeCellStatus::Terminated
                    | CodeModeCellStatus::Failed
                    | CodeModeCellStatus::Cancelled
                    | CodeModeCellStatus::Unknown => ItemLifecycle::Settled,
                };
            }
            *status == DynamicToolCallStatus::InProgress
        }
        _ => false,
    };
    if pending { ItemLifecycle::Pending } else { ItemLifecycle::Settled }
}
