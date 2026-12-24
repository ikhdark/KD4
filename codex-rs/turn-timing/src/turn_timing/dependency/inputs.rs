//! Resolve unique identities, owner endpoints and work spans for both terminal projections.

use std::collections::{HashMap, HashSet};

use codex_protocol::protocol::{
    ToolLifecycleBoundary, TurnTiming, TurnTimingModelRequest, TurnTimingToolCall,
    TurnTimingToolCallSource,
};
use serde_json::Value;

use super::{NS_PER_MS, Span, ns};
use crate::turn_timing::{NestedParentGap, ToolDispatchOutcome, labels::AttemptRetention};
use codex_protocol::timing::ModelAttemptOutcome;

type Unique<'a, K, V> = HashMap<K, Option<&'a V>>;

fn index_unique<'a, K: Eq + std::hash::Hash, V>(
    index: &mut Unique<'a, K, V>, key: K, row: &'a V,
) {
    index.entry(key).and_modify(|match_| *match_ = None).or_insert(Some(row));
}

pub(in crate::turn_timing) struct Inputs<'a> {
    nested: Unique<'a, (&'a str, &'a str), Value>,
    pub(super) parent_joins: Unique<'a, (&'a str, &'a str), Value>,
    executions: Unique<'a, &'a str, TurnTimingToolCall>,
    pub(super) nested_calls: Unique<'a, (&'a str, &'a str), TurnTimingToolCall>,
    legacy_parents: Unique<'a, &'a str, TurnTimingToolCall>,
    requests: Unique<'a, &'a str, Value>,
    tools: Unique<'a, &'a str, Value>,
    attempts: Unique<'a, &'a str, Value>,
    duplicate_attempt_ids: HashSet<&'a str>,
    requires_physical_attempts: bool,
}

pub(super) fn nested_key(call: &TurnTimingToolCall) -> Option<(&str, &str)> {
    Some((call.parent_cell_id.as_deref()?, call.runtime_tool_call_id.as_deref()?))
}

fn closure_rows<'a>(timing: &'a TurnTiming, name: &str) -> Option<&'a [Value]> {
    let packet = timing.measurement_evidence.as_ref()?.get(name)?;
    let rows = packet["rows"].as_array()?;
    let actual = packet["actualCount"].as_u64()?;
    if packet["schemaVersion"] != 1 || actual == u64::MAX { return None; }
    // Legacy incomplete maps could overwrite a duplicate key. Only the
    // keyed producer accounts for every duplicate, including at capacity.
    let (duplicates, dropped) = match (packet.get("duplicateCount"), packet.get("droppedCount")) {
        (None, None) => (0, 0),
        (Some(duplicates), Some(dropped)) => (duplicates.as_u64()?, dropped.as_u64()?),
        _ => return None,
    };
    let ambiguous = rows.iter().filter(|row| row["ambiguous"] == true).count() as u64;
    (packet["complete"].as_bool()? == (actual == rows.len() as u64)
        && (duplicates == 0) == (ambiguous == 0) && ambiguous <= duplicates
        && (rows.len() as u64).checked_add(duplicates)?.checked_add(dropped)? == actual)
        .then_some(rows)
}

fn index_closure<'a, K: Eq + std::hash::Hash>(
    index: &mut Unique<'a, K, Value>, key: K, row: &'a Value,
) {
    index.entry(key).and_modify(|value| *value = None)
        .or_insert_with(|| row.get("ambiguous").is_none().then_some(row));
}

impl<'a> Inputs<'a> {
    pub(in crate::turn_timing) fn new(timing: &'a TurnTiming) -> Self {
        let mut indexing = Self {
            nested: HashMap::new(), parent_joins: HashMap::new(), executions: HashMap::new(),
            nested_calls: HashMap::new(), legacy_parents: HashMap::new(),
            requests: HashMap::new(), tools: HashMap::new(), attempts: HashMap::new(),
            duplicate_attempt_ids: HashSet::new(),
            requires_physical_attempts: timing.measurement_evidence.as_ref()
                .is_some_and(|evidence| evidence["modelExecutionBasis"] == "physical_attempts_v1"),
        };
        let mut seen_attempts = HashSet::new();
        for attempt in timing.model_requests.iter().flat_map(|request| &request.physical_attempt_ids) {
            if !seen_attempts.insert(attempt.as_str()) {
                indexing.duplicate_attempt_ids.insert(attempt.as_str());
            }
        }
        if let Some(rows) = timing.measurement_evidence.as_ref()
            .and_then(|evidence| evidence["nestedDependencies"]["rows"].as_array())
        {
            for row in rows {
                if let Some(key) = row["cellId"].as_str().zip(row["runtimeCallId"].as_str()) {
                    index_unique(&mut indexing.nested, key, row);
                }
            }
        }
        for row in closure_rows(timing, "nestedParentJoins").into_iter().flatten() {
            if let Some(key) = row["cellId"].as_str().zip(row["runtimeCallId"].as_str()) {
                index_closure(&mut indexing.parent_joins, key, row);
            }
        }
        for tool in &timing.tool_calls {
            index_unique(&mut indexing.executions, tool.execution_id.0.as_str(), tool);
            match tool.source {
                TurnTimingToolCallSource::Direct => {
                    index_unique(&mut indexing.legacy_parents, tool.call_id.as_str(), tool);
                }
                TurnTimingToolCallSource::CodeMode => {
                    if let Some(key) = nested_key(tool) {
                        index_unique(&mut indexing.nested_calls, key, tool);
                    }
                }
            }
        }
        for row in closure_rows(timing, "requestOwnerClosures").into_iter().flatten() {
            if let Some(id) = row["samplingRequestId"].as_str() {
                index_closure(&mut indexing.requests, id, row);
            }
        }
        let mut seen_requests = HashSet::new();
        for id in timing.model_requests.iter().filter_map(|request| request.sampling_request_id.as_deref()) {
            if id.is_empty() || !seen_requests.insert(id) {
                indexing.requests.remove(id);
            }
        }
        for row in closure_rows(timing, "toolOwnerClosures").into_iter().flatten() {
            if let Some(id) = row["executionId"].as_str() {
                index_closure(&mut indexing.tools, id, row);
            }
        }
        if let Some(rows) = timing.recovery_telemetry.as_ref()
            .and_then(|telemetry| telemetry["attempts"].as_array())
        {
            for row in rows {
                if let Some(attempt) = row["attempt_id"].as_str() {
                    index_unique(&mut indexing.attempts, attempt, row);
                }
            }
        }
        indexing
    }

    pub(in crate::turn_timing) fn tool(&self, id: &str) -> Option<&'a TurnTimingToolCall> {
        self.executions.get(id).copied().flatten()
    }

    pub(super) fn nested_row(&self, call: &TurnTimingToolCall) -> Option<&'a Value> {
        let key = nested_key(call)?;
        if !self.nested_calls.get(&key).copied().flatten().is_some_and(|retained| std::ptr::eq(retained, call)) {
            return None;
        }
        self.nested.get(&key).copied().flatten()
    }

    pub(in crate::turn_timing) fn nested_parent(
        &self, call: &TurnTimingToolCall, allow_legacy: bool,
    ) -> Option<&'a TurnTimingToolCall> {
        let key = nested_key(call);
        let call_id = call.parent_call_id.as_deref()?;
        if key.is_some_and(|key| self.nested_calls.get(&key).is_some_and(Option::is_none)) {
            return None;
        }
        // A duplicate row or a supplied native execution that fails to match
        // must not silently fall back to a provider-visible ID.
        let row = key.and_then(|key| self.nested.get(&key));
        let parent = match row {
            Some(Some(row)) if !row["parentExecutionId"].is_null() => {
                self.tool(row["parentExecutionId"].as_str()?)?
            }
            Some(None) => return None,
            _ if allow_legacy => {
                let candidate = self.legacy_parents.get(call_id).copied().flatten()?;
                self.tool(candidate.execution_id.0.as_str())
                    .filter(|parent| std::ptr::eq(*parent, candidate))?
            }
            _ => return None,
        };
        (parent.source == TurnTimingToolCallSource::Direct && parent.call_id == call_id)
            .then_some(parent)
    }

    pub(in crate::turn_timing) fn delivered_release(&self, call: &TurnTimingToolCall) -> Option<u64> {
        if call.source == TurnTimingToolCallSource::Direct {
            return call.delivered_at_ms;
        }
        self.nested_row(call)?.get("releasedAtMs")?.as_u64()
    }

    pub(super) fn exact_relay_delivery(&self, timing: &TurnTiming, call: &TurnTimingToolCall) -> Option<u64> {
        let id = call.execution_id.0.as_str();
        if call.source != TurnTimingToolCallSource::Direct || call.delivered_at_ms.is_none()
            || !self.tool(id).is_some_and(|retained| std::ptr::eq(retained, call))
        {
            return None;
        }
        let inventory = timing.measurement_evidence.as_ref()?.get("toolRelayDeliveries")?;
        if inventory["basis"] != "relay_delivery_turn_monotonic_ns" {
            return None;
        }
        inventory["byExecutionId"].get(id)?.as_u64()
    }

    // A stopped local sampling owner supplies a typed cessation, not provider
    // completion. Bind to both the sampling identity and its physical inventory.
    pub(in crate::turn_timing) fn request_end(&self, request: &TurnTimingModelRequest) -> Option<u64> {
        if request.completed_ms.is_some() { return request.completed_ms; }
        let dispatch = request.dispatch_ms?;
        let row = self.requests.get(request.sampling_request_id.as_deref()?).copied().flatten()?;
        if row["basis"] != "sampling_future_scope_exit" || row["providerCompleted"] != false
            || row["dispatchMs"].as_u64()? != dispatch
            || !row["physicalAttemptIds"].as_array().is_some_and(|ids| ids.iter()
                .map(Value::as_str)
                .eq(request.physical_attempt_ids.iter().map(|id| Some(id.as_str()))))
        { return None; }
        row["ownerEndMs"].as_u64().filter(|end| *end >= dispatch)
    }

    pub(super) fn missing_join_reason(
        &self, child: &TurnTimingToolCall, parent: Option<&TurnTimingToolCall>,
    ) -> &'static str {
        let join = nested_key(child).and_then(|key| self.parent_joins.get(&key));
        let gap = self.nested_row(child).and_then(|row| row.get("parentJoinGap"));
        if join.is_some_and(Option::is_none) || (join.is_some() && gap.is_some()) {
            return NestedParentGap::Ambiguous.as_str();
        }
        if let Some(gap) = gap {
            return gap.as_str().and_then(NestedParentGap::from_wire)
                .map_or("nested_parent_join_invalid", NestedParentGap::as_str);
        }
        let cancelled = |call: &TurnTimingToolCall| matches!(
            call.outcome.as_deref().and_then(ToolDispatchOutcome::from_wire),
            Some(ToolDispatchOutcome::Cancelled | ToolDispatchOutcome::Interrupted | ToolDispatchOutcome::Aborted)
        );
        if cancelled(child) || parent.is_some_and(cancelled) {
            NestedParentGap::Cancelled.as_str()
        } else if join.is_some() {
            "nested_parent_join_not_usable"
        } else {
            "nested_parent_join_not_recorded"
        }
    }

    // A cancelled/interrupted dispatch owner can close its own work envelope;
    // a cessation is never a result release or evidence of success.
    pub(in crate::turn_timing) fn tool_owner_end(&self, call: &TurnTimingToolCall) -> Option<u64> {
        let outcome = call.outcome.as_deref().and_then(ToolDispatchOutcome::from_wire)?;
        let typed_owner_cut = match call.source {
            TurnTimingToolCallSource::Direct => matches!(outcome, ToolDispatchOutcome::Cancelled | ToolDispatchOutcome::Interrupted),
            TurnTimingToolCallSource::CodeMode => outcome == ToolDispatchOutcome::Interrupted,
        };
        if !typed_owner_cut
            || call.delivered_at_ms.is_some() || call.output_model_visible_at_ms.is_some()
        { return None; }
        let row = self.tools.get(call.execution_id.0.as_str()).copied().flatten()?;
        if row["basis"] != "tool_dispatch_owner_exit" || row["deliveredAtOwnerExit"] != false
            || row["acceptedMs"].as_u64() != call.accepted_at_ms
            || row["outcome"].as_str() != Some(outcome.as_str())
        { return None; }
        row["ownerEndMs"].as_u64()
    }

    /// Model execution excludes transport retry gaps. Single older rows with
    /// no matching transport evidence retain their historical endpoint basis.
    pub(in crate::turn_timing) fn model_attempts(&self, request: &'a TurnTimingModelRequest) -> Option<Vec<Attempt<'a>>> {
        let id = request.sampling_request_id.as_deref().unwrap_or_default();
        let dispatch = ns(request.dispatch_ms)?;
        let request_end = ns(self.request_end(request));
        let legacy = || Some(vec![Attempt {
            start: dispatch, end: request_end?, request: id,
            owner_end: request.completed_ms.is_none(),
        }]);
        let ids = &request.physical_attempt_ids;
        if ids.iter().any(|attempt| attempt.is_empty() || self.duplicate_attempt_ids.contains(attempt.as_str())) {
            return None;
        }
        if ids.is_empty() || (ids.len() == 1 && !self.attempts.contains_key(ids[0].as_str())) {
            // A dropped transport row is a gap, not a legacy logical envelope.
            return if self.requires_physical_attempts { None } else { legacy() };
        }
        let mut physical: Vec<Attempt<'_>> = Vec::with_capacity(ids.len());
        for (index, physical_id) in ids.iter().enumerate() {
            let row = self.attempts.get(physical_id.as_str()).copied().flatten()?;
            if id.is_empty() || row["request_id"].as_str() != Some(id) {
                return None;
            }
            let start = attempt_endpoint(&row["start_time"])?;
            let retention = row["retention_status"].as_str().and_then(AttemptRetention::from_wire);
            let (end, owner_end) = match (attempt_endpoint(&row["end_time"]), retention) {
                (Some(end), Some(AttemptRetention::Complete))
                    if row["outcome"].as_str().and_then(ModelAttemptOutcome::from_wire).is_some() => (end, false),
                (None, Some(AttemptRetention::Incomplete)) if row["end_time"].is_null()
                    && index + 1 == ids.len() && request.completed_ms.is_none() =>
                    (request_end?, true),
                _ => return None,
            };
            if (index == 0 && start != dispatch) || start > end
                || physical.last().is_some_and(|prior| prior.end > start)
            { return None; }
            physical.push(Attempt { start, end, request: id, owner_end });
        }
        Some(physical)
    }
}

fn attempt_endpoint(value: &Value) -> Option<u64> {
    // MeasurementCapture serializes integer nanoseconds as seconds. Recover
    // that precision before truncating, as public_ms does for the same clock
    // sample. Rounding to milliseconds can put an attempt past its owner.
    let seconds = value.as_f64().filter(|seconds| *seconds >= 0.0)?;
    let nanos = (seconds * 1e9).round();
    if nanos >= u64::MAX as f64 {
        return None;
    }
    Some(nanos as u64 / NS_PER_MS * NS_PER_MS)
}

pub(in crate::turn_timing) struct Attempt<'a> {
    pub(in crate::turn_timing) start: u64,
    pub(in crate::turn_timing) end: u64,
    pub(super) request: &'a str,
    pub(super) owner_end: bool,
}

/// Pair observed HandlerStart/HandlerReturn events. A legacy row without
/// event history retains the scalar handler interval; a reentered row without
/// matching pairs cannot stand for a continuous handler envelope.
pub(in crate::turn_timing) fn handler_lifecycle_is_partial(timing: &TurnTiming, call: &TurnTimingToolCall) -> bool {
    timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence["toolHandlerLifecycleOmissions"]["byExecutionId"]
            .get(call.execution_id.0.as_str()))
        .and_then(Value::as_u64)
        .is_some_and(|count| count != 0)
}

pub(in crate::turn_timing) fn handler_spans(call: &TurnTimingToolCall) -> Option<Vec<Span>> {
    let mut work = Vec::new();
    let mut open = None;
    for event in &call.lifecycle_events {
        match event.boundary {
            ToolLifecycleBoundary::HandlerStart if open.is_none() => {
                open = ns(Some(event.at_ms));
            }
            ToolLifecycleBoundary::HandlerReturn => {
                let start = open.take()?;
                let end = ns(Some(event.at_ms))?;
                if start > end || work.last().is_some_and(|&(_, prior)| prior > start) {
                    return None;
                }
                work.push((start, end));
            }
            ToolLifecycleBoundary::HandlerStart => return None,
            _ => {}
        }
    }
    if open.is_some() { return None; }
    if !work.is_empty() {
        return Some(work);
    }
    match (call.handler_entry_at_ms, call.handler_exit_at_ms) {
        (None, None) => Some(work),
        (Some(start), Some(end)) if start <= end && call.reentry_count == 0 =>
            Some(vec![(ns(Some(start))?, ns(Some(end))?)]),
        _ => None,
    }
}
