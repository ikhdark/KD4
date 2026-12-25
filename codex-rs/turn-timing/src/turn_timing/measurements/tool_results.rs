//! Owns evidence about what a tool execution returned.

use serde_json::Value;
use serde_json::json;

use super::Capture;
use super::LIMIT;
use super::super::*;
use crate::turn_timing::measurements::TurnTimingState;
use crate::turn_timing::measurements::u128_to_u64_ms;

impl Capture {
    /// Evidence of one dispatch snapshot whose tool row is retained.
    pub(in crate::turn_timing) fn retained_dispatch(
        &mut self, execution: &ToolExecutionId, omitted_handler_events: u32, relay_delivered_at_ns: Option<u64>,
    ) {
        self.tool_handler_lifecycle_omissions(execution, omitted_handler_events);
        if let Some(at_ns) = relay_delivered_at_ns {
            self.tool_relay_delivery_ns(execution, at_ns);
        }
    }

    fn tool_relay_delivery_ns(&mut self, execution: &ToolExecutionId, at_ns: u64) {
        if self.tool_relay_deliveries.len() < LIMIT {
            self.enabled = true;
            self.tool_relay_deliveries.entry(execution.0.clone()).or_insert(at_ns);
        }
    }

    fn tool_handler_lifecycle_omissions(&mut self, execution: &ToolExecutionId, count: u32) {
        if count == 0 {
            return;
        }
        self.enabled = true;
        // Called only for retained timings. Repeated lifecycle snapshots may
        // race relay completion; do not replace a later count with an older one.
        self.tool_handler_lifecycle_omissions.entry(execution.0.clone())
            .and_modify(|retained| *retained = (*retained).max(count))
            .or_insert(count);
    }

    pub(in crate::turn_timing) fn output(&mut self, execution: &str, row: Value) {
        self.enabled = true;
        // This is called once by the result-return owner, before retention.
        // Repeated identities are not a second successful observation.
        self.actual_outputs = self.actual_outputs.saturating_add(1);
        if !row.is_object() || self.outputs.len() >= LIMIT || self.outputs.contains_key(execution) {
            self.dropped_outputs = self.dropped_outputs.saturating_add(1);
            return;
        }
        self.outputs.insert(execution.to_owned(), row);
    }

    /// Exit of an accepted tool's dispatch owner (its timing guard), including
    /// cancelled/interrupted work. Not delivery, release or tool success.
    pub(in crate::turn_timing) fn tool_owner_end(&mut self, execution: &str, accepted_ms: Option<u64>,
                                 owner_end_ms: Option<u64>, outcome: Option<&str>, delivered: bool) {
        self.enabled = true;
        self.tool_owner_ends.record(execution.to_owned(), json!({
            "executionId":execution, "acceptedMs":accepted_ms, "ownerEndMs":owner_end_ms,
            "outcome":outcome, "deliveredAtOwnerExit":delivered,
            "basis":"tool_dispatch_owner_exit"}));
    }
}

impl TurnTimingState {
    /// Reuse the byte count from the actual nested-result serializer. This is
    /// not canonical artifact size, caller-visible text, or provider tokens.
    pub fn record_native_nested_result(&self, call: &str, cell: &str, runtime_call: &str,
                                       parent: Option<&str>, bytes: usize) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_nested_results = capture.actual_nested_results.saturating_add(1);
        if bytes == 0 || capture.nested_results.len() >= LIMIT || capture.nested_results.contains_key(call) {
            capture.dropped_nested_results = capture.dropped_nested_results.saturating_add(1);
            return;
        }
        capture.nested_results.insert(call.to_owned(), json!({
            "callId":call, "parentCallId":parent, "parentCellId":cell,
            "runtimeToolCallId":runtime_call, "rawToolResultBytes":bytes,
            "byteAccounting":"native_nested_result_json_v1",
            "evidenceRef":format!("native:nested-result:{call}")
        }));
    }

    /// The owner supplies an observed Instant, not a duration subtracted from a
    /// later timestamp. A foreign/pre-turn clock observation stays unavailable.
    pub fn record_artifact_recovery(
        &self,
        call: &str,
        started: std::time::Instant,
        ended: std::time::Instant,
        facts: Value,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let elapsed_at = |instant| {
            let start = state.started_sample?;
            (self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id()))
                .then(|| codex_protocol::timing::process_monotonic_ns_at(instant))
                .flatten()?
                .checked_sub(start.time.monotonic_ns)
        };
        let start_ns = elapsed_at(started);
        let end_ms = (ended >= started).then(|| elapsed_at(ended)).flatten().map(u128_to_u64_ms);
        let preceding = start_ns.and_then(|at| state.preceding_request_id(at)).map(str::to_owned);
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_artifact_recoveries = capture.actual_artifact_recoveries.saturating_add(1);
        if capture.artifact_recoveries.len() >= LIMIT {
            capture.dropped_artifact_recoveries = capture.dropped_artifact_recoveries.saturating_add(1);
            return;
        }
        // A later generation can reuse a provider wire call ID. This owner
        // records one row per handler attempt, rather than a deduplicated call.
        let mut key = (call.to_owned(), 0);
        let mut event_id = format!("artifact:{call}");
        if capture.artifact_recoveries.contains_key(&key) {
            key.1 = capture.actual_artifact_recoveries;
            event_id = format!("artifact-attempt:{}:{call}", key.1);
        }
        capture.artifact_recoveries.insert(key, json!({
            "event_id":event_id, "call_id":call,
            "after_request_id":preceding,
            "mechanism":"artifact_retrieval", "start_ms":start_ns.map(u128_to_u64_ms), "end_ms":end_ms,
            "clock_id":self.clock.domain_id(), "facts":facts,
            "evidence_ref":format!("native:artifact-recovery:{call}")
        }));
        drop(state);
        if codex_protocol::timing::observations::enabled() {
            self.observe_runtime("recovery_artifact_attempt", call, json!({
                "started_ms":start_ns.map(u128_to_u64_ms), "ended_ms":end_ms,
                "basis":"read_tool_output_owner_includes_failed_and_abandoned_attempts"}));
        }
    }

    pub fn record_tool_output_measurement(&self, call_id: &str, execution_id: &str, row: Value) {
        let mut state = self.state();
        state.measurements.app_server.result(execution_id, self.clock.sample().time.monotonic_ns);
        if state.completed_snapshot.is_some() { return; }
        if row.is_null() {
            state.measurements.output(execution_id, row);
            return;
        }
        let mut row = row;
        row["outputId"] = json!(execution_id);
        row["executionId"] = json!(execution_id);
        row["callId"] = json!(call_id);
        row["ordinal"] = json!(0);
        state.measurements.output(execution_id, row);
    }
}
