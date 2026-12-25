//! Records which execution started, released or joined another.

use codex_protocol::protocol::ToolExecutionId;
use serde_json::json;

use crate::turn_timing::CausalAgentKind;
use crate::turn_timing::NestedParentGap;
use crate::turn_timing::labels::ParentJoinBasis;
use crate::turn_timing::measurements::LIMIT;
use crate::turn_timing::measurements::TurnTimingState;
use crate::turn_timing::measurements::u128_to_u64_ms;

impl crate::turn_timing::measurements::Capture {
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
}
