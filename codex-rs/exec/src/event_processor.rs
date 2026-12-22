//! Shared event handling and final-message selection for both output modes.
//! Human output and JSONL keep their own item rendering and stream state.

pub(super) mod human;
pub(crate) mod jsonl;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItem;
use codex_core::config::Config;
use codex_file_system::BoundOutput;
use codex_protocol::protocol::SessionConfiguredEvent;
use crate::exec_events::CodeModeCellStatus;

pub(crate) const MAX_ITEM_ID_BYTES: usize = 512;

// The renderers track displayed identities; recovery has a separate evidence budget.
fn can_track_output_item(id: &str, tracked: usize) -> bool {
    id.len() <= MAX_ITEM_ID_BYTES && tracked < 32_768
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexStatus {
    Running,
    InitiateShutdown,
}

pub(crate) trait EventProcessor: Send {
    fn set_output_cancellation(&mut self, cancelled: Arc<AtomicBool>);

    /// Host observations only: neither hook acknowledges provider acceptance or client rendering.
    fn record_turn_submission(&mut self) {}

    fn record_server_notification_received(&mut self, _at_ns: Option<u64>) {}

    /// Reports a candidate this renderer selected, not merely an item observed
    /// by the transport. Recovery uses this after the output acknowledgement.
    fn has_streamed_final_message(&self) -> bool;

    /// Print summary of effective configuration and user prompt.
    fn print_config_summary(
        &mut self,
        config: &Config,
        prompt: &str,
        session_configured: &SessionConfiguredEvent,
    );

    /// Handle a single typed app-server notification emitted by the agent.
    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus;

    /// Handle a local exec warning that is not represented as an app-server notification.
    fn process_warning(&mut self, message: String) -> CodexStatus;

    /// Handle an unrecoverable failure in exec's local app-server event stream.
    fn process_event_stream_error(&mut self, message: String);

    /// Invocation failure after core completion; never invent a second terminal
    /// or revoke an already accepted final artifact.
    fn process_invocation_error(&mut self, message: String);

    /// Return a delivery failure so the runtime can shut down before returning it.
    fn take_output_error(&mut self) -> Option<std::io::Error> {
        None
    }

    fn print_final_stdout(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    /// `output` is the last-message destination bound before the agent started.
    fn print_final_output(&mut self, _output: Option<BoundOutput>) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes through the destination bound before sandboxed tools ran, so tool
/// activity cannot redirect this unsandboxed write through a link or rename.
pub(crate) fn handle_last_message(
    last_agent_message: Option<&str>,
    output_file: &Path,
    output: BoundOutput,
) -> std::io::Result<bool> {
    let message = last_agent_message.unwrap_or_default();
    output.write(message.as_bytes()).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "failed to write last message file {}: {error}",
                output_file.display()
            ),
        )
    })?;
    Ok(last_agent_message.is_none())
}

/// Preserve the first stderr failure and never retry an unusable sink. In
/// human mode this does not revoke an independently accepted stdout or file.
#[derive(Default)]
pub(crate) struct FallibleStderr {
    error: Option<std::io::Error>,
    failed: bool,
    cancelled: Option<Arc<AtomicBool>>,
}

impl FallibleStderr {
    pub(crate) fn set_cancellation(&mut self, cancelled: Arc<AtomicBool>) {
        self.cancelled = Some(cancelled);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.as_ref().is_some_and(|stop| stop.load(Ordering::Acquire))
    }

    pub(crate) fn write(&mut self, args: std::fmt::Arguments<'_>) {
        use std::io::Write;
        if !self.failed && !self.cancelled()
            && let Err(error) = std::io::stderr().write_fmt(args)
        {
            self.failed = true;
            self.error = Some(std::io::Error::new(error.kind(), format!("stderr: {error}")));
        }
    }

    pub(crate) fn take_error(&mut self) -> Option<std::io::Error> {
        self.error.take()
    }
}

/// Bounded selector for streamed and recovered items. Only the best eligible
/// message is retained; narration and interrupted prefixes are not answers.
#[derive(Default)]
pub(crate) struct FinalMessageSelection {
    message: Option<(String, String)>,
    rank: u8,
}

impl FinalMessageSelection {
    /// Returns whether this is the selected item. Do not recopy an equivalent
    /// snapshot on replay or when recovering a previously delivered item.
    pub(crate) fn observe(&mut self, item: &ThreadItem) -> bool {
        let Some((text, rank)) = final_message_candidate(item) else {
            return false;
        };
        if rank < self.rank {
            return false;
        }
        if !self.matches(item) {
            self.message = Some((item.id().to_owned(), text.to_owned()));
        }
        self.rank = rank;
        true
    }

    pub(crate) fn message(&self) -> Option<&str> {
        self.message.as_ref().map(|(_, text)| text.as_str())
    }

    pub(crate) fn take_message(&mut self) -> Option<String> {
        self.rank = 0;
        self.message.take().map(|(_, text)| text)
    }

    pub(crate) fn matches(&self, item: &ThreadItem) -> bool {
        self.message.as_ref().is_some_and(|(id, text)| {
            final_message_candidate(item)
                .is_some_and(|(candidate, _)| id == item.id() && text == candidate)
        })
    }

    pub(crate) fn accept_receipt(&mut self, message: Option<&str>) -> Option<String> {
        if self.message() == message {
            self.take_message()
        } else {
            self.take_message();
            message.map(str::to_owned)
        }
    }
}

pub(crate) fn final_message_candidate(item: &ThreadItem) -> Option<(&str, u8)> {
    use codex_protocol::models::MessagePhase;
    match item {
        ThreadItem::AgentMessage {
            text,
            phase: Some(MessagePhase::FinalAnswer),
            interruption: None,
            ..
        } => Some((text, 3)),
        ThreadItem::AgentMessage {
            text,
            phase: None,
            interruption: None,
            ..
        } => Some((text, 2)),
        _ => None,
    }
}

/// A compact, collision-resistant identity for untracked JSONL item IDs and emitted
/// records. Stream serialized bytes into the digest instead of retaining bodies.
#[derive(Default)]
pub(crate) struct EvidenceDigest(sha2::Sha256);

impl std::io::Write for EvidenceDigest {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl EvidenceDigest {
    pub(crate) fn of_text(text: &str) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(text.as_bytes()).into()
    }

    pub(crate) fn of_record(record: &impl serde::Serialize) -> Option<[u8; 32]> {
        use sha2::Digest;
        let mut writer = Self::default();
        serde_json::to_writer(&mut writer, record).ok()?;
        Some(writer.0.finalize().into())
    }
}

/// Some(None) is an authoritative no-final receipt, not missing evidence.
pub(crate) fn authoritative_final_message(
    notification: &codex_app_server_protocol::TurnCompletedNotification,
) -> Option<Option<&str>> {
    if let Some(result) = notification
        .surfaced_result
        .as_ref()
        .or(notification.turn.surfaced_result.as_ref())
    {
        return Some(result.canonical_message.as_deref());
    }
    notification
        .timing
        .as_ref()
        .or(notification.turn.timing.as_ref())
        .and_then(|timing| timing.final_answer.as_ref())
        .map(|answer| answer.message.as_ref().map(|message| message.text.as_str()))
}

fn is_code_mode_cell(namespace: Option<&str>, tool: &str) -> bool {
    namespace == Some("codex.internal") && tool == "code_mode_cell"
}

impl CodeModeCellStatus {
    // Explicit yield and termination refine the generic dynamic-call status.
    // Missing or unrecognized state must still use the server's typed status.
    fn from_call(arguments: &serde_json::Value, status: &DynamicToolCallStatus) -> Self {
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
    use codex_app_server_protocol::CollabAgentToolCallStatus;
    use codex_app_server_protocol::CommandExecutionStatus;
    use codex_app_server_protocol::McpToolCallStatus;
    use codex_app_server_protocol::PatchApplyStatus;

    let pending = match item {
        ThreadItem::CommandExecution { status, .. } => {
            *status == CommandExecutionStatus::InProgress
        }
        ThreadItem::FileChange { status, .. } => *status == PatchApplyStatus::InProgress,
        ThreadItem::McpToolCall { status, .. } => *status == McpToolCallStatus::InProgress,
        ThreadItem::ContextCompaction { status, .. } => {
            *status == codex_app_server_protocol::ContextCompactionStatus::InProgress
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

/// Bound live evidence without retaining or resending a growing transcript.
pub(crate) fn bounded_progress_text(mut text: String) -> (String, bool) {
    const MAX_PROGRESS_BYTES: usize = 16 * 1024;
    if text.len() <= MAX_PROGRESS_BYTES {
        return (text, false);
    }
    let mut end = MAX_PROGRESS_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

