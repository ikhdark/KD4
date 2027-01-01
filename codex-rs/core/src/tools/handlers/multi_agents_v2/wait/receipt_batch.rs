//! Retain a bounded set of exact receipts already fetched by a selected wait.
//! Individual durable recovery remains available if batching cannot complete.

use super::super::ReportBudget;
use super::super::ReportSnapshot;
use super::super::retain_snapshot;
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
    pub(super) fn new(receipts: Vec<AgentReceipt>) -> Self {
        let mut batch = Self {
            receipts: Vec::new(),
            budget: ReportBudget(READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES - r#"{"receipts":[]}"#.len()),
        };
        for receipt in receipts {
            batch.push(receipt);
        }
        batch
    }

    fn push(&mut self, receipt: AgentReceipt) {
        // Reserve a separator per entry. One that does not fit keeps its own locator.
        let free = self.budget.0;
        if self.budget.charge(&receipt) && self.budget.0 > 1 {
            self.budget.0 -= 1;
            self.receipts.push(receipt);
        } else {
            self.budget.0 = free;
        }
    }

    pub(super) async fn retain(self, session: &Arc<Session>, call_id: &str) -> Option<Value> {
        if self.receipts.len() < 2 {
            return None;
        }
        let canonical = Arc::new(codex_tools::CanonicalToolResult::json(json!({
            "receipts": self.receipts,
        })));
        let artifact_id = retain_snapshot(session, call_id.to_string(), &canonical).await.ok()?;
        Some(ReportSnapshot::Receipts(self.receipts.len()).recovery(
            &artifact_id,
            canonical.exact_bytes,
            &canonical.sha256,
        ))
    }
}
