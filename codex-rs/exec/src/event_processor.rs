//! Shared event handling and final-message selection for both output modes.
//! Human output and JSONL keep their own item rendering and stream state.

mod evidence_digest;
mod final_message;
pub(super) mod human;
mod item_lifecycle;
pub(crate) mod jsonl;
mod stderr_sink;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use codex_app_server_protocol_types::ServerNotification;
use codex_core::config::Config;
use codex_file_system::BoundOutput;
use codex_protocol::protocol::SessionConfiguredEvent;
pub(crate) use evidence_digest::EvidenceDigest;
pub(crate) use final_message::FinalMessageSelection;
pub(crate) use final_message::authoritative_final_message;
pub(crate) use final_message::final_message_candidate;
pub(crate) use item_lifecycle::ItemLifecycle;
pub(crate) use item_lifecycle::item_is_in_progress;
pub(crate) use item_lifecycle::item_lifecycle;
pub(crate) use stderr_sink::FallibleStderr;
use item_lifecycle::is_code_mode_cell;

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

fn no_last_message_warning(path: &Path) -> String {
    format!("Warning: no last agent message; wrote empty content to {}", path.display())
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
