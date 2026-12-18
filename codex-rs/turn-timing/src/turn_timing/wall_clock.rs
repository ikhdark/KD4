//! Derived wall-clock profile of one terminal turn record.
//!
//! Every value comes from evidence already frozen in the same `TurnTiming`:
//! the activity timeline, blocking waits, the native dependency graph,
//! request/tool rows, recovery telemetry and the accepted-final tail. This
//! projection never changes scheduling, adds a timer or fills a missing
//! endpoint. Operation endpoints are millisecond offsets; timeline and graph
//! values are nanoseconds on the same turn clock. Unions are not additive with
//! the exclusive partition, and no value is a proven saving or causal verdict.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::protocol::TurnTimingModelRequest;
use codex_protocol::protocol::TurnTimingToolCall;
use codex_protocol::protocol::TurnTimingToolCallSource;
use serde_json::Value;
use serde_json::json;

use super::dependency::{Inputs, handler_lifecycle_is_partial, handler_spans};

mod critical_path;
mod execution;
mod scheduling;

use critical_path::{
    analyze_graph, critical_path_duration, critical_share, recovery_amplification,
    regression_components,
};
use execution::{delegation, execution_latency, initialization_burden, material_progress};
use scheduling::{
    concurrency_metrics, idle_gaps, queueing_attribution, scheduler_latency, synchronization_wait,
};

const SCHEMA_VERSION: u16 = 1;
const MAX_REASONS: usize = 16;

type Span = (u64, u64);

fn ns(ms: Option<u64>) -> Option<u64> {
    ms?.checked_mul(1_000_000)
}

fn span(start: Option<u64>, end: Option<u64>) -> Option<Span> {
    let (start, end) = (start?, end?);
    (start <= end).then_some((start, end))
}

/// Sorted, disjoint, nonempty spans.
fn merged(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(start, end)| start < end);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

fn length(spans: &[Span]) -> u64 {
    spans
        .iter()
        .fold(0u64, |sum, (start, end)| sum.saturating_add(end.saturating_sub(*start)))
}

/// Intersection of two merged span lists.
fn intersect(a: &[Span], b: &[Span]) -> Vec<Span> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn ratio(numerator: u64, denominator: u64) -> Value {
    if denominator == 0 {
        Value::Null
    } else {
        json!(numerator as f64 / denominator as f64)
    }
}

fn summary(spans: &[Span]) -> Value {
    json!({
        "count": spans.len(),
        "sumNs": length(spans),
        "unionNs": length(&merged(spans.to_vec())),
        "maxNs": spans.iter().map(|(start, end)| end - start).max().unwrap_or(0),
    })
}

fn status(gaps: &BTreeSet<&'static str>) -> &'static str {
    if gaps.is_empty() { "available" } else { "partial" }
}

fn reasons(gaps: &BTreeSet<&'static str>) -> Vec<&'static str> {
    gaps.iter().take(MAX_REASONS).copied().collect()
}

fn unavailable(reason: &str) -> Value {
    json!({"status": "unavailable", "reason": reason})
}

struct ToolOperation<'a> {
    call: &'a TurnTimingToolCall,
    envelope: Option<Span>,
    execution: Vec<Span>,
    dispatch_wait: Option<Span>,
    children: Vec<Span>,
    has_children: bool,
}

struct Operations<'a> {
    models: Vec<(&'a TurnTimingModelRequest, Span)>,
    tools: Vec<ToolOperation<'a>>,
    sampling_ready: Vec<Span>,
    gaps: BTreeSet<&'static str>,
}

impl<'a> Operations<'a> {
    fn collect(timing: &'a TurnTiming, duration: u64, inputs: &Inputs<'a>) -> Self {
        let clip = |(start, end): Span| (start.min(duration), end.min(duration));
        let mut gaps = BTreeSet::new();
        let mut models = Vec::new();
        for request in &timing.model_requests {
            if request.dispatch_ms.is_none() {
                continue; // Not a physical transport entry.
            }
            match inputs.model_attempts(request) {
                Some(attempts) => {
                    for attempt in attempts {
                        if attempt.end > duration {
                            gaps.insert("model_request_endpoint_invalid");
                        } else {
                            models.push((request, (attempt.start, attempt.end)));
                        }
                    }
                }
                None => {
                    // The logical envelope is not a substitute for missing
                    // physical endpoints: it can include transport backoff.
                    gaps.insert("model_physical_attempt_span_missing_or_ambiguous");
                }
            }
        }
        let mut tools = timing.tool_calls.iter().map(|call| {
            let end = inputs.delivered_release(call).or_else(|| inputs.tool_owner_end(call));
            let envelope = span(ns(call.accepted_at_ms), ns(end)).map(clip);
            if envelope.is_none() {
                gaps.insert("tool_envelope_endpoint_missing");
            }
            if handler_lifecycle_is_partial(timing, call) {
                gaps.insert("tool_handler_lifecycle_truncated");
            }
            let execution = if let Some(spans) = handler_spans(call) {
                spans.into_iter().map(clip).collect()
            } else {
                gaps.insert("tool_execution_endpoint_missing");
                Vec::new()
            };
            ToolOperation {
                call, envelope, execution,
                dispatch_wait: span(ns(call.accepted_at_ms), ns(call.handler_entry_at_ms)).map(clip),
                children: Vec::new(), has_children: false,
            }
        }).collect::<Vec<_>>();
        let indices = timing.tool_calls.iter().enumerate()
            .map(|(index, call)| (call.execution_id.0.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut links = Vec::new();
        let mut unresolved = BTreeSet::new();
        for (index, operation) in tools.iter().enumerate() {
            if operation.call.source != TurnTimingToolCallSource::CodeMode {
                continue;
            }
            match inputs.nested_parent(operation.call, true) {
                Some(parent) => links.push((indices[parent.execution_id.0.as_str()], index)),
                None => {
                    unresolved.extend(operation.call.parent_call_id.as_deref());
                    gaps.insert("nested_parent_ambiguous_or_missing");
                }
            }
        }
        for (parent, child) in links {
            tools[parent].has_children = true;
            if let Some(envelope) = tools[child].envelope {
                tools[parent].children.push(envelope);
            }
        }
        if !unresolved.is_empty() {
            for operation in &mut tools {
                // An ambiguous older wrapper cannot be counted alongside
                // its possible child as definite leaf work.
                if operation.call.source == TurnTimingToolCallSource::Direct
                    && unresolved.contains(operation.call.call_id.as_str())
                {
                    operation.has_children = true;
                }
            }
        }
        let sampling_ready = sampling_ready_spans(timing, duration, &mut gaps);
        Self {
            models,
            tools,
            sampling_ready,
            gaps,
        }
    }

    /// Model physical attempts and tool handler executions without nested children.
    fn leaf_executions(&self) -> Vec<Span> {
        self.models
            .iter()
            .map(|(_, envelope)| *envelope)
            .chain(
                self.tools
                    .iter()
                    .filter(|operation| !operation.has_children)
                    .flat_map(|operation| operation.execution.iter().copied()),
            )
            .collect()
    }

    /// Accepted-but-not-entered tools and ready-but-not-dispatched sampling.
    fn ready_waits(&self) -> Vec<Span> {
        self.tools
            .iter()
            .filter_map(|operation| operation.dispatch_wait)
            .chain(self.sampling_ready.iter().copied())
            .collect()
    }
}

fn sampling_ready_spans(
    timing: &TurnTiming, duration: u64, gaps: &mut BTreeSet<&'static str>,
) -> Vec<Span> {
    if let Some(packet) = timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence.get("samplingReadySpans"))
    {
        if packet["complete"] != true {
            gaps.insert("sampling_ready_inventory_incomplete");
        }
        let Some(rows) = packet["rows"].as_array() else {
            gaps.insert("sampling_ready_inventory_incomplete");
            return Vec::new();
        };
        let mut requests = HashMap::new();
        for request in &timing.model_requests {
            if let Some(id) = request.sampling_request_id.as_deref() {
                requests.entry(id).and_modify(|row| *row = None).or_insert(Some(request));
            }
        }
        let mut dispatches = BTreeMap::new();
        for row in rows {
            let Some((request_id, attempt_id)) = row["samplingRequestId"].as_str()
                .zip(row["physicalAttemptId"].as_str())
            else {
                gaps.insert("sampling_ready_dispatch_ambiguous_or_invalid");
                continue;
            };
            let endpoints = requests.get(request_id).copied().flatten().and_then(|request| {
                let ready = span(row["readyAtNs"].as_u64(), row["dispatchedAtNs"].as_u64())?;
                (ready.1 <= duration
                    && request.dispatch_ms == Some(ready.1 / 1_000_000)
                    && request.physical_attempt_ids.iter().any(|id| id == attempt_id))
                    .then_some(ready)
            });
            if dispatches.entry((request_id, attempt_id)).and_modify(|entry| *entry = None)
                .or_insert(endpoints).is_none()
            {
                gaps.insert("sampling_ready_dispatch_ambiguous_or_invalid");
            }
        }
        return dispatches.into_values().flatten().collect();
    }
    // Historical packets had only tool-carried readiness for continuations.
    let mut dispatches = BTreeMap::new();
    for call in &timing.tool_calls {
        if let (Some(resumed), Some(wait)) =
            (ns(call.model_resumed_at_ms), call.ready_to_sample_to_dispatch_ns)
        {
            dispatches.entry(resumed).or_insert(wait);
        }
    }
    dispatches.into_iter().map(|(resumed, wait)|
        (resumed.saturating_sub(wait).min(duration), resumed.min(duration))).collect()
}

fn share(numerator: u64, exclusive: u64, duration: u64, valid: bool) -> Value {
    if !valid {
        return unavailable("timing_profile_invalid");
    }
    if duration == 0 {
        return unavailable("zero_turn_duration");
    }
    json!({
        "status": "available",
        "ratio": ratio(numerator, duration),
        "numeratorNs": numerator,
        "denominatorNs": duration,
        "exclusiveOnlyRatio": ratio(exclusive, duration),
        "exclusiveOnlyNs": exclusive,
    })
}

fn request_inventory_complete(timing: &TurnTiming) -> bool {
    let generations = timing
        .model_requests
        .iter()
        .map(|request| request.generation_index)
        .collect::<BTreeSet<_>>();
    timing.model_request_history_truncated == Some(false)
        && generations
            .into_iter()
            .eq(0..timing.counters.logical_generation_count)
        && timing.counters.saturation_count == 0
}

fn tool_inventory_complete(timing: &TurnTiming) -> bool {
    timing.tool_closure.has_complete_coverage()
        && timing.tool_call_timing_overflow == 0
        && timing.tool_calls.len() == timing.tool_closure.accepted_count as usize
}

/// Builds `performanceObservations.wallClockProfile` for a terminal record.
pub(super) fn snapshot(timing: &TurnTiming) -> Value {
    let duration = timing.inclusive_duration_ns;
    let timeline = timing.activity_timeline.as_ref();
    let exact = timeline.is_some_and(|timeline| {
        timeline.version == 1
            && !timeline.tail_unknown
            && timeline.coverage_complete
            && timeline.dropped_intervals == 0
            && timeline.duration_ns == duration
    });
    let inputs = Inputs::new(timing);
    let mut ops = Operations::collect(timing, duration, &inputs);
    if !request_inventory_complete(timing) {
        ops.gaps.insert("incomplete_request_inventory");
    }
    if !tool_inventory_complete(timing) {
        ops.gaps.insert("incomplete_tool_inventory");
    }
    let parents = ops
        .tools
        .iter()
        .filter(|operation| operation.has_children)
        .map(|operation| operation.call.execution_id.0.as_str())
        .collect::<BTreeSet<_>>();
    let path = analyze_graph(timing.dependency_graph.as_ref(), &parents);
    let (utilization, work_span, amplification) = critical_share(&path, duration);
    let (efficiency, effective, overlap, opportunity, serialization) =
        concurrency_metrics(&ops, timing, duration);
    let (first, last, post) = material_progress(timing, duration);
    let valid = timing.profile_valid;
    let unions = &timing.unions;
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "basis": "derived_from_this_terminal_turn_timing",
        "contract": "codex-rs/turn-timing/src/turn_timing/wall_clock.rs",
        "clockDomainId": timeline.and_then(|timeline| timeline.clock_domain_id.clone()),
        "turnDurationNs": duration,
        "coverage": {
            "profileValid": valid,
            "activityTimelineExact": exact,
            "dependencyGraphComplete": path.is_ok(),
            "requestInventoryComplete": request_inventory_complete(timing),
            "toolInventoryComplete": tool_inventory_complete(timing),
            "blockingEvidenceRecorded": timeline.is_some_and(|timeline| timeline.blocking.is_some()),
            "operationGaps": reasons(&ops.gaps),
            "resolution": "operation endpoints are millisecond offsets; timeline and graph spans are nanoseconds",
        },
        "metrics": {
            "criticalPathDuration": critical_path_duration(&path),
            "exclusiveExecutionLatency": execution_latency(&ops, duration, true),
            "inclusiveExecutionLatency": execution_latency(&ops, duration, false),
            "inferenceWaitRatio": share(unions.model_active_union_ns, timing.exclusive.model_only_ns, duration, valid),
            "toolWaitRatio": share(unions.tool_active_union_ns, timing.exclusive.tool_only_ns, duration, valid),
            "schedulerInducedLatency": scheduler_latency(&ops, timing),
            "synchronizationWaitTime": synchronization_wait(timing, duration),
            "parallelExecutionEfficiency": efficiency,
            "effectiveConcurrency": effective,
            "executionOverlapRatio": overlap,
            "idleGapDuration": idle_gaps(&ops, timing, exact),
            "criticalPathUtilization": utilization,
            "workSpanRatio": work_span,
            "queueingDelayAttribution": queueing_attribution(&ops, timing, duration),
            "latencyAmplificationFactor": amplification,
            "processInitializationBurden": initialization_burden(&ops, timing, duration),
            "timeToFirstMaterialProgress": first,
            "timeToLastMaterialProgress": last,
            "postCompletionOverhead": post,
            "wallClockRegressionAttribution": regression_components(timing, &path),
            "parallelismOpportunityRatio": opportunity,
            "avoidableSerializationTime": serialization,
            "recoveryLatencyAmplification": recovery_amplification(&ops, timing, &path, duration),
            "delegationBreakEvenLatency": delegation(&ops, timing, &inputs),
            "endToEndSpeedupEfficiency": {
                "status": "requires_matched_comparison",
                "inputs": ["turnDurationNs", "metrics.wallClockRegressionAttribution.components",
                    "metrics.inclusiveExecutionLatency.classes"],
            },
        },
    })
}
