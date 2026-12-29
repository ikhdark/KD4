//! Follows one output from receipt to dequeue in an embedded client.

use serde_json::json;

use super::enqueue_runtime_at;
use super::runtime_async_enabled;
use super::super::super::Receipt;
use super::super::super::occurrence_now;

/// Transfer this token with the exact output to its queue and mark dequeue there.
/// Both endpoints use this process clock; cross-process timestamps are not mixed.
/// Verify retention and causal references in the journal before using a pair
/// as dequeue evidence.
#[derive(Debug)]
pub struct ClientRenderReceipt {
    receipt: Receipt,
    thread: String,
    turn: String,
    output: String,
    revision: String,
}

impl ClientRenderReceipt {
    pub fn received(thread: &str, turn: &str, output: &str, revision: &str) -> Option<Self> {
        if !runtime_async_enabled() || output.is_empty() || revision.is_empty() {
            return None;
        }
        let at_ns = occurrence_now()?;
        let receipt = enqueue_runtime_at(
            at_ns,
            "client_output_received",
            thread,
            turn,
            output,
            json!({"revision":revision}),
        )?;
        Some(Self {
            receipt,
            thread: thread.into(),
            turn: turn.into(),
            output: output.into(),
            revision: revision.into(),
        })
    }

    pub fn dequeued(&self) {
        let Some(at_ns) = occurrence_now() else { return };
        let _ = enqueue_runtime_at(
            at_ns,
            "client_output_dequeued",
            &self.thread,
            &self.turn,
            &self.output,
            json!({"receipt_id":self.receipt.id, "revision":self.revision}),
        );
    }
}
