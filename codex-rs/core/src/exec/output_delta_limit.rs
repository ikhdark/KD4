//! Owns how much live output one command may stream to clients.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;

/// Limit both event count and bytes emitted per exec call.
/// Aggregation still collects full output; only the live event stream is capped.
pub(crate) const MAX_EXEC_OUTPUT_DELTAS_PER_CALL: usize = 10_000;

const MAX_EXEC_OUTPUT_DELTA_BYTES_PER_CALL: usize = DEFAULT_OUTPUT_BYTES_CAP;

pub(crate) const EXEC_OUTPUT_DELTA_CAP_NOTICE: &[u8] =
    b"\n[command output live updates capped; final output and retained-output recovery continue]\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputDeltaDecision {
    Emit,
    EmitCapNotice,
    Suppress,
}

#[derive(Debug, Default)]
pub(crate) struct OutputDeltaLimiter {
    emitted: AtomicUsize,
    emitted_bytes: AtomicUsize,
    cap_notice_emitted: AtomicBool,
}

impl OutputDeltaLimiter {
    pub(crate) fn is_suppressed(&self) -> bool {
        self.cap_notice_emitted.load(Ordering::Acquire)
    }

    pub(crate) fn claim(&self, chunk_bytes: usize) -> OutputDeltaDecision {
        if self.is_suppressed() {
            return OutputDeltaDecision::Suppress;
        }
        if self.emitted.fetch_add(1, Ordering::Relaxed) < MAX_EXEC_OUTPUT_DELTAS_PER_CALL
            && self.emitted_bytes.try_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                bytes.checked_add(chunk_bytes)
                    .filter(|total| *total <= MAX_EXEC_OUTPUT_DELTA_BYTES_PER_CALL)
            }).is_ok()
        {
            OutputDeltaDecision::Emit
        } else if self
            .cap_notice_emitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            OutputDeltaDecision::EmitCapNotice
        } else {
            OutputDeltaDecision::Suppress
        }
    }
}
