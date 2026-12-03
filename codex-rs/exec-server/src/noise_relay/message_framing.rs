use std::time::Duration;

use codex_exec_server_protocol::JSONRPCMessage;
use tokio::time::Instant;

use crate::ExecServerError;
use crate::connection::MAX_JSONRPC_MESSAGE_LEN;

const LENGTH_PREFIX_BYTES: usize = size_of::<u32>();
const JSONRPC_PROGRESS_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const JSONRPC_PROGRESS_TIMEOUT_REASON: &str =
    "Noise relay JSON-RPC frame progress timed out";
pub(crate) const NOISE_RECORD_PLAINTEXT_LEN: usize = 60 * 1024;
// Retain ordinary working buffers, but release occasional multi-megabyte responses.
const MAX_RETAINED_BUFFER_CAPACITY: usize = 1024 * 1024;

/// Serialize one JSON-RPC message into the encrypted record byte stream.
///
/// Clatter limits an individual Noise message to 65,535 bytes, while valid
/// exec-server responses can be much larger. A four-byte authenticated length
/// prefix lets the caller split this byte stream into bounded Noise records and
/// lets the receiver reconstruct exact JSON-RPC message boundaries.
pub(crate) fn frame_jsonrpc_message(message: &JSONRPCMessage) -> Result<Vec<u8>, ExecServerError> {
    frame_jsonrpc_message_with_limit(message, MAX_JSONRPC_MESSAGE_LEN)
}

fn frame_jsonrpc_message_with_limit(
    message: &JSONRPCMessage,
    limit: usize,
) -> Result<Vec<u8>, ExecServerError> {
    // Match stdio/WebSocket response-overflow semantics: a single oversized
    // operation result becomes an ID-bound error, not a shared Noise shutdown.
    // Requests/notifications still fail atomically at the same byte ceiling.
    let mut framed =
        crate::connection::serialize_jsonrpc_message_with_headroom(message, limit, LENGTH_PREFIX_BYTES)?;
    let message_len = framed.len() - LENGTH_PREFIX_BYTES;
    framed[..LENGTH_PREFIX_BYTES].copy_from_slice(&(message_len as u32).to_be_bytes());
    Ok(framed)
}

/// Incrementally reconstructs authenticated JSON-RPC messages from Noise records.
///
/// The length prefix is encrypted along with the message. It is still bounded
/// here so a bad authenticated peer cannot grow the reassembly buffer forever.
#[derive(Default)]
pub(crate) struct JsonRpcMessageDecoder {
    buffered: Vec<u8>,
    partial_progress_at: Option<Instant>,
}

impl JsonRpcMessageDecoder {
    pub(crate) fn progress_deadline(&self) -> Option<Instant> {
        self.partial_progress_at
            .map(|at| at + JSONRPC_PROGRESS_TIMEOUT)
    }

    pub(crate) fn exclude_read_pause(&mut self, paused_at: Instant, now: Instant) {
        if let Some(at) = &mut self.partial_progress_at {
            *at += now.saturating_duration_since(paused_at.max(*at));
        }
    }

    /// Deliver each complete message before parsing the next boundary. A
    /// malformed suffix cannot retract an already delivered valid prefix.
    /// Retain complete messages beyond the caller's bounded delivery capacity.
    /// An empty record drains already authenticated bytes without reading more.
    pub(crate) fn push_with_limit(
        &mut self,
        plaintext_record: &[u8],
        max_messages: usize,
        mut deliver: impl FnMut(JSONRPCMessage) -> Result<(), ExecServerError>,
    ) -> Result<(), ExecServerError> {
        if plaintext_record.len() > NOISE_RECORD_PLAINTEXT_LEN {
            return Err(ExecServerError::Protocol(
                "Noise relay plaintext record exceeds maximum length".to_string(),
            ));
        }
        self.buffered.extend_from_slice(plaintext_record);

        // One record can finish multiple messages, and one message can span
        // multiple records. Parse only after the authenticated length prefix
        // and the full declared payload are present.
        let mut consumed = 0;
        for _ in 0..max_messages {
            let Some(prefix) = self.buffered.get(consumed..consumed + LENGTH_PREFIX_BYTES) else {
                break;
            };
            let message_len =
                u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]) as usize;
            // Reject the authenticated length before waiting for its payload.
            if message_len == 0 || message_len > MAX_JSONRPC_MESSAGE_LEN {
                return Err(ExecServerError::Protocol(
                    "Noise relay JSON-RPC message has invalid length".to_string(),
                ));
            }
            let framed_len = consumed + LENGTH_PREFIX_BYTES + message_len;
            if self.buffered.len() < framed_len {
                break;
            }
            deliver(serde_json::from_slice(
                &self.buffered[consumed + LENGTH_PREFIX_BYTES..framed_len],
            )?)?;
            consumed = framed_len;
        }
        if consumed > 0
            && self.buffered.capacity() > MAX_RETAINED_BUFFER_CAPACITY
            && self.buffered.len() - consumed <= MAX_RETAINED_BUFFER_CAPACITY
        {
            self.buffered = self.buffered[consumed..].to_vec();
        } else {
            self.buffered.drain(..consumed);
        }

        // Even before a message is complete, keep reassembly memory bounded.
        if self.buffered.len() > LENGTH_PREFIX_BYTES + MAX_JSONRPC_MESSAGE_LEN {
            return Err(ExecServerError::Protocol(
                "Noise relay JSON-RPC reassembly buffer exceeds maximum length".to_string(),
            ));
        }
        // A complete frame retained by the delivery limit is local work, not
        // missing peer data. An empty drain must not refresh a partial frame.
        let partial = !self.buffered.is_empty()
            && match self.buffered.first_chunk::<LENGTH_PREFIX_BYTES>() {
                Some(prefix) => {
                    let len = u32::from_be_bytes(*prefix) as usize;
                    (1..=MAX_JSONRPC_MESSAGE_LEN).contains(&len)
                        && self.buffered.len() - LENGTH_PREFIX_BYTES < len
                }
                None => true,
            };
        if !partial {
            self.partial_progress_at = None;
        } else if !plaintext_record.is_empty() || consumed != 0 || self.partial_progress_at.is_none()
        {
            self.partial_progress_at = Some(Instant::now());
        }
        Ok(())
    }
}

