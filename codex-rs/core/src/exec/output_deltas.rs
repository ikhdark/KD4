//! Owns publishing the live output of one command as deltas on UTF-8 boundaries.

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;

use super::output_delta_limit::EXEC_OUTPUT_DELTA_CAP_NOTICE;
use super::output_delta_limit::OutputDeltaDecision;
use super::output_delta_limit::OutputDeltaLimiter;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::unified_exec::utf8_chunks::split_valid_utf8_prefix_with_max;

/// Upper bound for a single ExecCommandOutputDelta chunk.
///
/// Retained output is already capped, but we also cap per-event payload size so
/// downstream event consumers (especially app-server JSON-RPC) don't have to
/// process arbitrarily large delta payloads.
const OUTPUT_DELTA_MAX_BYTES: usize = 8192;

/// Deltas are best effort: an unavailable or full event queue drops them.
pub(crate) struct OutputDeltas<'a> {
    session: &'a Session,
    turn: &'a TurnContext,
    call_id: &'a str,
    limiter: OutputDeltaLimiter,
    pending_stdout: Vec<u8>,
    pending_stderr: Vec<u8>,
    /// Whether something is missing since the last delta of stdout and of stderr.
    has_gap: [bool; 2],
}

impl<'a> OutputDeltas<'a> {
    pub(crate) fn new(session: &'a Session, turn: &'a TurnContext, call_id: &'a str) -> Self {
        Self {
            session,
            turn,
            call_id,
            limiter: OutputDeltaLimiter::default(),
            pending_stdout: Vec::new(),
            pending_stderr: Vec::new(),
            has_gap: [false; 2],
        }
    }

    pub(crate) fn push(&mut self, stream: ExecOutputStream, bytes: &[u8]) {
        let suppressed = self.limiter.is_suppressed();
        let pending = self.pending(&stream);
        if suppressed {
            pending.clear();
            return;
        }
        pending.extend_from_slice(bytes);
        self.emit_pending(stream, /*flush_incomplete*/ false);
    }

    /// Publishes what is still held back once no more output can arrive.
    pub(crate) fn flush(&mut self) {
        for stream in [ExecOutputStream::Stdout, ExecOutputStream::Stderr] {
            self.emit_pending(stream, /*flush_incomplete*/ true);
        }
    }

    /// A gap means that a held incomplete code point can no longer be completed.
    pub(crate) fn mark_gap(&mut self, marker: &[u8]) {
        for stream in [ExecOutputStream::Stdout, ExecOutputStream::Stderr] {
            let tail = std::mem::take(self.pending(&stream));
            if !tail.is_empty() {
                // Only an incomplete scalar is retained. Publish its lossy form so
                // downstream streaming decoders cannot carry it across the same gap.
                self.emit(stream, String::from_utf8_lossy(&tail).as_bytes());
            }
        }
        // What was skipped can have belonged to either stream.
        self.has_gap = [true; 2];
        self.emit(ExecOutputStream::Stdout, marker);
    }

    fn pending(&mut self, stream: &ExecOutputStream) -> &mut Vec<u8> {
        match stream {
            ExecOutputStream::Stdout => &mut self.pending_stdout,
            ExecOutputStream::Stderr => &mut self.pending_stderr,
        }
    }

    fn emit_pending(&mut self, stream: ExecOutputStream, flush_incomplete: bool) {
        let mut pending = std::mem::take(self.pending(&stream));
        let mut remaining = pending.as_slice();
        while !self.limiter.is_suppressed() {
            let Some(prefix) = split_valid_utf8_prefix_with_max(
                &mut remaining,
                OUTPUT_DELTA_MAX_BYTES,
                flush_incomplete,
            ) else {
                break;
            };
            self.emit(stream.clone(), prefix);
        }
        let consumed = pending.len() - remaining.len();
        if self.limiter.is_suppressed() {
            pending.clear();
        } else {
            pending.drain(..consumed);
        }
        *self.pending(&stream) = pending;
    }

    fn emit(&mut self, stream: ExecOutputStream, chunk: &[u8]) {
        let index = usize::from(stream == ExecOutputStream::Stderr);
        let (chunk, is_capped) = match self.limiter.claim(chunk.len()) {
            OutputDeltaDecision::Emit => (chunk.to_vec(), false),
            OutputDeltaDecision::EmitCapNotice => (EXEC_OUTPUT_DELTA_CAP_NOTICE.to_vec(), true),
            OutputDeltaDecision::Suppress => return,
        };
        let is_sent = self.session.try_send_live_event(Event {
            id: self.turn.sub_id.clone(),
            msg: EventMsg::ExecCommandOutputDelta(ExecCommandOutputDeltaEvent {
                call_id: self.call_id.to_string(),
                stream,
                chunk,
                gap_before: self.has_gap[index] || is_capped,
            }),
        });
        self.has_gap[index] = !is_sent;
    }
}
