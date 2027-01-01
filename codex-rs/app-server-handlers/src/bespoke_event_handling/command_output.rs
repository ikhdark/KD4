//! Decodes per-stream UTF-8 and feeds the same display to live and rejoining observers.

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::CommandOutputReplay;
use codex_app_server_protocol_types::CommandExecutionOutputDeltaNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_protocol::ThreadId;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;
use std::collections::HashMap;

/// A thread listener owns the decoder for exactly one event stream generation.
#[derive(Default)]
pub(crate) struct CommandOutputDecoder {
    replay: CommandOutputReplay,
    // Decoding retains only incomplete UTF-8 suffixes (at most three bytes).
    suffixes: HashMap<(String, String, bool), Vec<u8>>,
}

impl CommandOutputDecoder {
    pub(super) fn start(&mut self, turn_id: &str, item_id: &str) {
        self.suffixes.retain(|(turn, item, _), _| turn != turn_id || item != item_id);
        self.replay.start(turn_id, item_id);
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&str, &str) -> bool) {
        self.suffixes.retain(|(turn, item, _), _| keep(turn, item));
        self.replay.retain(keep);
    }

    pub(crate) fn append_display_tail(
        &self,
        state: &crate::thread_state::ThreadState,
        prefix: &mut Vec<ServerNotification>,
    ) {
        self.replay.append_to(state, prefix);
    }
    pub(super) fn push(
        &mut self,
        thread_id: ThreadId,
        turn_id: String,
        event: ExecCommandOutputDeltaEvent,
    ) -> Option<ServerNotification> {
        let ExecCommandOutputDeltaEvent { call_id, stream, chunk, gap_before } = event;
        if gap_before {
            self.replay.mark_gap(&turn_id, &call_id, &stream);
        }
        let key = (turn_id, call_id, stream == ExecOutputStream::Stderr);
        let mut bytes = match self.suffixes.remove(&key) {
            Some(mut suffix) => {
                suffix.extend(chunk);
                suffix
            }
            None => chunk,
        };
        let (delta, decoding_lossy) = match String::from_utf8(bytes) {
            Ok(delta) => (delta, false),
            Err(error) => {
                let mut invalid = error.utf8_error();
                bytes = error.into_bytes();
                let mut offset = 0;
                let mut decoding_lossy = false;
                loop {
                    offset += invalid.valid_up_to();
                    let Some(len) = invalid.error_len() else {
                        let incomplete = bytes.split_off(offset);
                        if bytes.is_empty() {
                            self.suffixes.insert(key, incomplete);
                            return None;
                        }
                        self.suffixes.insert(key.clone(), incomplete);
                        break;
                    };
                    decoding_lossy = true;
                    offset += len;
                    match std::str::from_utf8(&bytes[offset..]) {
                        Ok(_) => break,
                        Err(next) => invalid = next,
                    }
                }
                (String::from_utf8_lossy(&bytes).into_owned(), decoding_lossy)
            }
        };
        Some(self.notification(thread_id, key.0, key.1, stream, delta, decoding_lossy))
    }

    pub(super) async fn finish(
        &mut self,
        thread_id: ThreadId,
        turn_id: &str,
        call_id: &str,
        outgoing: &ThreadScopedOutgoingMessageSender,
    ) {
        for stream in [ExecOutputStream::Stdout, ExecOutputStream::Stderr] {
            let key = (turn_id.to_owned(), call_id.to_owned(), stream == ExecOutputStream::Stderr);
            if let Some(bytes) = self.suffixes.remove(&key) {
                outgoing.send_server_notification(self.notification(
                    thread_id, key.0, key.1, stream,
                    String::from_utf8_lossy(&bytes).into_owned(), /*decoding_lossy*/ true,
                )).await;
            }
        }
        self.replay.finish(turn_id, call_id);
    }

    fn notification(
        &mut self,
        thread_id: ThreadId,
        turn_id: String,
        item_id: String,
        stream: ExecOutputStream,
        delta: String,
        decoding_lossy: bool,
    ) -> ServerNotification {
        let mut notification = CommandExecutionOutputDeltaNotification {
            thread_id: thread_id.to_string(),
            turn_id,
            item_id,
            delta,
            stream,
            decoding_lossy,
            display: None,
        };
        self.replay.record(&mut notification);
        ServerNotification::CommandExecutionOutputDelta(notification)
    }
}
