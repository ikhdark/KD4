//! Follows one output from receipt to paint in a client.

use serde_json::json;

use super::enqueue_runtime_at;
use super::runtime_async_enabled;
use super::super::super::Receipt;
use super::super::super::occurrence_now;

/// Transfer this token with the exact output to its frontend. Mark dequeue and
/// scheduling at their owning boundaries, and paint only after that revision is painted.
/// All endpoints use this process clock; cross-process timestamps are not mixed.
/// The front end carries admitted IDs; verify retention and causal references
/// in the journal before using a pair as paint or dequeue evidence.
#[derive(Debug)]
pub struct ClientRenderReceipt {
    receipt: Receipt,
    thread: String,
    turn: String,
    output: String,
    revision: String,
    scheduled: Option<Receipt>,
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
            scheduled: None,
        })
    }

    pub fn scheduled(&mut self, ui: &str, active_sessions: u32) {
        if self.scheduled.is_none()
            && let Some(at_ns) = occurrence_now()
        {
            self.scheduled = enqueue_runtime_at(
                at_ns,
                "client_output_scheduled",
                &self.thread,
                &self.turn,
                &self.output,
                json!({"receipt_id":self.receipt.id, "revision":self.revision,
                    "ui_id":ui, "active_sessions":active_sessions}),
            );
        }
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

    pub fn painted(self) {
        self.record_paint(None);
    }

    /// Prefer this when the frontend has an independently observed target view.
    pub fn painted_in(self, displayed_thread_id: &str) {
        self.record_paint(Some(displayed_thread_id));
    }

    fn record_paint(self, displayed_thread_id: Option<&str>) {
        let Some(at_ns) = occurrence_now() else { return };
        let displayed_thread_id = displayed_thread_id.unwrap_or(&self.thread);
        let _ = enqueue_runtime_at(
            at_ns,
            "client_output_painted",
            &self.thread,
            &self.turn,
            &self.output,
            json!({"receipt_id":self.receipt.id, "revision":self.revision,
                "scheduled_id":self.scheduled.as_ref().map(|receipt| &receipt.id),
                "displayed_thread_id":displayed_thread_id, "source":"paint_ack"}),
        );
    }
}
