//! Retain a bounded set of exact receipts already fetched by a selected wait.
//! Individual durable recovery remains available if batching cannot complete.

use super::super::ReportBudget;
use crate::session::Session;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use codex_agent_task_store::AgentReceipt;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;

pub(super) struct ReceiptBatch {
    receipts: Vec<AgentReceipt>,
    budget: ReportBudget,
}

impl ReceiptBatch {
    pub(super) fn new() -> Self {
        Self {
            receipts: Vec::new(),
            budget: ReportBudget(READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES - r#"{"receipts":[]}"#.len()),
        }
    }

    pub(super) fn push(&mut self, receipt: AgentReceipt) {
        // Reserve a separator per entry. Never advertise a partial batch.
        if self.budget.0 == 0 {
            return;
        }
        if serde_json::to_writer(&mut self.budget, &receipt).is_err() || self.budget.0 <= 1 {
            self.receipts.clear();
            self.budget.0 = 0;
            return;
        }
        self.budget.0 -= 1;
        self.receipts.push(receipt);
    }

    pub(super) async fn retain(self, session: &Arc<Session>, call_id: &str) -> Option<Value> {
        if self.receipts.len() < 2 {
            return None;
        }
        let canonical = Arc::new(codex_tools::CanonicalToolResult::json(json!({
            "receipts": self.receipts,
        })));
        let artifact = session.create_source_snapshot_artifact(
            call_id.to_string(), Arc::clone(&canonical), None,
        ).await;
        let artifact_id = artifact.artifact_id().filter(|_| {
            artifact.complete && artifact.retained_bytes == canonical.exact_bytes
                && artifact.unavailable_ranges.is_empty()
        })?;
        Some(json!({
            "tool": "read_tool_output",
            "arguments": {
                "artifact_id": artifact_id,
                "selectors": [{"kind": "json_pointer", "pointer": "/receipts"}],
            },
            "receipt_count": self.receipts.len(),
            "canonical_sha256": canonical.sha256,
            "canonical_bytes": canonical.exact_bytes,
        }))
    }
}
