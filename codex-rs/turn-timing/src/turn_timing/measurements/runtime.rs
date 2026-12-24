//! Runtime observation binding, causal links and tool-result evidence.

use codex_protocol::protocol::ToolExecutionId;
use serde_json::{Value, json};

use super::{LIMIT, TurnTimingState, u128_to_u64_ms};
use crate::turn_timing::{CausalAgentKind, NestedParentGap, labels::ParentJoinBasis};

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum JournalStatus {
    Expected,
    Unavailable,
}

impl JournalStatus {
    fn prepared(ready: bool) -> Self {
        if ready { Self::Expected } else { Self::Unavailable }
    }
}

impl super::Capture {
    fn nested_parent_gap(&mut self, key: &str, reason: NestedParentGap) {
        if let Some(row) = self.nested_dependencies.get_mut(key) {
            row["parentJoinGap"] = json!(if row.get("parentJoinGap").is_some() {
                NestedParentGap::Ambiguous
            } else {
                reason
            });
        } else {
            self.dropped_causal_records = self.dropped_causal_records.saturating_add(1);
        }
    }
}

impl TurnTimingState {
    /// Binds a new cell to the native execution that started it. A later
    /// observation or reused model call ID must never replace that owner.
    pub fn record_nested_cell_parent(&self, cell: &str, parent: ToolExecutionId) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        if capture.nested_cell_parents.len() >= LIMIT || capture.nested_cell_parents.contains_key(cell) {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        capture.nested_cell_parents.insert(cell.to_owned(), parent);
    }

    /// Runtime-owned async provenance, independent of model arguments or text.
    pub fn record_nested_dependencies(&self, cell: &str, call: &str, parent: Option<&str>,
                                      predecessors: Option<Vec<String>>) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        let key = format!("{cell}:{call}");
        if capture.nested_dependencies.len() >= LIMIT || capture.nested_dependencies.contains_key(&key) {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        let predecessors = predecessors.filter(|rows| rows.len() <= 128
            && rows.iter().all(|id| !id.is_empty() && id.len() <= 256));
        capture.nested_dependencies.insert(key, json!({"cellId":cell, "runtimeCallId":call,
            "parentCallId":parent, "predecessors":predecessors}));
    }

    pub fn record_nested_result_release(&self, cell: &str, call: &str) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let at = state.event_offset_ns(self.clock.sample().time.monotonic_ns);
        if let Some(row) = state.measurements.nested_dependencies.get_mut(&format!("{cell}:{call}")) {
            row["releasedAtMs"] = json!(at.map(u128_to_u64_ms));
            row["releasedAtNs"] = json!(at.and_then(|at| u64::try_from(at).ok()));
        }
    }

    /// Harness-authored steering delivered this turn, counted per kind.
    pub fn record_steering_notice(&self, kind: &'static str) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let count = state.measurements.steering_notices.entry(kind).or_default();
        *count = count.saturating_add(1);
    }

    /// What the first tool continuation after a delivered advice notice did:
    /// `changed` is the notice's own criterion, decided by its owner.
    /// Only armed guards can have an outcome; replacement or turn end can leave none.
    pub fn record_steering_outcome(&self, kind: &'static str, changed: bool) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let counts = state.measurements.steering_outcomes.entry(kind).or_default();
        let count = &mut counts[usize::from(!changed)];
        *count = count.saturating_add(1);
    }

    /// Recorded when a nested result is delivered to the suspended in-process
    /// module: one row per result, with the span the module waited for it.
    pub fn record_nested_parent_join(
        &self,
        cell: &str,
        runtime_call: &str,
        suspended_at: std::time::Instant,
        resumed_at: std::time::Instant,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let offset = |at| {
            let absolute = codex_protocol::timing::process_monotonic_ns_at(at)?;
            u64::try_from(state.event_offset_ns(absolute)?).ok()
        };
        let span = offset(suspended_at).zip(offset(resumed_at)).filter(|(start, end)| start < end);
        let capture = &mut state.measurements;
        let key = format!("{cell}:{runtime_call}");
        let Some((start, end)) = span else {
            capture.nested_parent_gap(&key, NestedParentGap::TimingUnavailable);
            return;
        };
        capture.enabled = true;
        capture.nested_parent_joins.record(key, json!({
            "basis":ParentJoinBasis::ResumedByNestedResult.as_str(),
            "cellId":cell, "runtimeCallId":runtime_call,
            "suspendedAtNs":start, "resumedAtNs":end,
        }));
    }

    /// An explicit non-wake or unavailable clock is not an empty wait span.
    pub fn record_nested_parent_unavailable(&self, cell: &str, runtime_call: &str, reason: NestedParentGap) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        state.measurements.nested_parent_gap(&format!("{cell}:{runtime_call}"), reason);
    }

    /// The spawn/wait owner supplies the actual child identity and execution.
    /// `at_ms` is captured before launch for forks, at observed settlement for joins.
    pub fn record_causal_agent(&self, kind: &str, child: &str, execution: &str, at_ms: u64) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        if capture.causal_agents.len() >= LIMIT || CausalAgentKind::from_wire(kind).is_none() {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        capture.causal_agents.push(json!({"kind":kind, "childSession":child,
            "executionId":execution, "atMs":at_ms}));
    }

    pub fn observe_runtime(&self, kind: &str, operation: &str, data: Value) {
        if !codex_protocol::timing::observations::enabled() { return; }
        if let Some(scope) = self.observation_scope.get() {
            let _ = codex_protocol::timing::observations::record(kind, "", scope, operation, data);
        }
    }

    fn bound_runtime_observation_scope(&self) -> Option<&str> {
        if self.runtime_observation_bound.load(std::sync::atomic::Ordering::Acquire) {
            self.observation_scope.get().map(String::as_str)
        } else {
            None
        }
    }

    pub fn runtime_async_observations_enabled(&self) -> bool {
        self.bound_runtime_observation_scope().is_some()
            && codex_protocol::timing::observations::runtime_async_enabled()
    }

    pub fn observe_runtime_queued(&self, kind: &str, operation: &str, data: Value) {
        if let Some(scope) = self.bound_runtime_observation_scope() {
            let _ = codex_protocol::timing::observations::enqueue_runtime(
                kind, "", scope, operation, data,
            );
        }
    }

    /// Use the existing scope identity without waiting for a timing-state owner.
    /// Terminal publication and its timeout never enter the synchronous journal.
    pub fn observe_core_terminal(
        &self,
        turn: &str,
        outcome: codex_protocol::timing::observations::CoreTerminalOutcome,
        persist: bool,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_core_terminal(scope, turn, outcome, persist);
        }
    }

    pub fn observe_agent_joined(
        &self,
        operation: &str,
        join: codex_protocol::timing::observations::AgentJoinObservation,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_agent_joined(scope, operation, join);
        }
    }

    pub fn bind_runtime_observations(&self, thread: &str, turn: &str) {
        if !codex_protocol::timing::observations::enabled() { return; }
        let state = self.state();
        let scope = self.observation_scope.get();
        let origin = state.started_sample.map(|sample| sample.time.monotonic_ns);
        drop(state);
        let terminal_journal = JournalStatus::prepared(codex_protocol::timing::observations::prepare_terminal_lane());
        let runtime_async_journal =
            JournalStatus::prepared(codex_protocol::timing::observations::prepare_runtime_async_lane());
        let _ = codex_protocol::timing::observations::record(
            "scope_bound", thread, turn, scope.map_or("", String::as_str),
            json!({"origin_ns":origin, "terminal_journal":terminal_journal,
                "runtime_async_journal":runtime_async_journal}));
        if scope.is_some() {
            self.runtime_observation_bound.store(true, std::sync::atomic::Ordering::Release);
        }
    }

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
