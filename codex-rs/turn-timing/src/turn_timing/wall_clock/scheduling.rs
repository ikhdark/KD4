//! Scheduler waits, queue attribution and concurrency over ready and active spans.

use std::collections::BTreeMap;

use codex_protocol::protocol::{TurnTiming, TurnTimingToolCall};
use codex_protocol::timing::TurnTimingBlockingCategory;
use serde_json::Value;
use serde_json::json;

use super::{
    MetricStatus, Operations, Span, intersect, length, merged, ns, ratio, reasons, span, status, summary,
    unavailable,
};

const MAX_QUEUE_ROWS: usize = 32;

/// Parts of merged `a` not covered by merged `b`.
fn subtract(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut j = 0;
    for &(start, end) in a {
        let mut cursor = start;
        while j < b.len() && b[j].1 <= cursor {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].0 < end {
            if b[k].0 > cursor {
                out.push((cursor, b[k].0));
            }
            cursor = cursor.max(b[k].1);
            k += 1;
        }
        if cursor < end {
            out.push((cursor, end));
        }
    }
    out
}

/// Peak concurrency plus time covered by exactly one and by at least two spans.
fn concurrency(spans: &[Span]) -> (u32, Vec<Span>, Vec<Span>) {
    let mut events = Vec::with_capacity(spans.len() * 2);
    for &(start, end) in spans.iter().filter(|(start, end)| start < end) {
        events.push((start, 1i64));
        events.push((end, -1i64));
    }
    // Ends sort before starts at equal times, so touching spans never overlap.
    events.sort_unstable();
    let (mut active, mut peak, mut previous) = (0i64, 0i64, 0u64);
    let (mut single, mut multi) = (Vec::new(), Vec::new());
    for (at, delta) in events {
        if at > previous {
            if active == 1 {
                single.push((previous, at));
            } else if active >= 2 {
                multi.push((previous, at));
            }
        }
        previous = at;
        active += delta;
        peak = peak.max(active);
    }
    (u32::try_from(peak).unwrap_or(u32::MAX), merged(single), merged(multi))
}

fn sum_tool_durations(
    calls: &[TurnTimingToolCall], precise: impl Fn(&TurnTimingToolCall) -> Option<u64>,
    ms: impl Fn(&TurnTimingToolCall) -> Option<u64>,
) -> u64 {
    calls.iter().filter_map(|call| precise(call).or_else(|| ns(ms(call))))
        .fold(0u64, u64::saturating_add)
}

/// Do not claim a zero positioned union for a positive measured wait whose
/// endpoint offsets both rounded to the same millisecond.
fn queue_position(position: Option<Span>, precise: Option<u64>) -> Option<Span> {
    position.filter(|&(start, end)| start != end || precise.is_none_or(|duration| duration == 0))
}

pub(super) fn scheduler_latency(ops: &Operations<'_>, timing: &TurnTiming) -> Value {
    let tool_waits = ops
        .tools
        .iter()
        .filter_map(|operation| operation.dispatch_wait)
        .collect::<Vec<_>>();
    let all = merged(ops.ready_waits());
    let calls = timing.tool_calls.as_slice();
    json!({
        "status": status(&ops.gaps),
        "valueNs": length(&all),
        "scope": "application_ready_to_dispatch_waits_not_os_scheduler_contention",
        "toolDispatch": summary(&tool_waits),
        "samplingDispatch": summary(&ops.sampling_ready),
        "toolDispatchComponentsNs": {
            "itemToFirstPoll": sum_tool_durations(calls, |call| call.duration_ns.item_to_first_poll, |call| call.item_to_first_poll_ms),
            "parallelGateWait": sum_tool_durations(calls, |call| call.duration_ns.parallel_gate_wait, |call| call.parallel_gate_wait_ms),
            "authorizationCoordination": sum_tool_durations(calls, |call| call.duration_ns.authorization_state_coordination, |call| call.authorization_state_coordination_ms),
            "preToolHook": sum_tool_durations(calls, |call| call.duration_ns.pre_tool_hook, |call| call.pre_tool_hook_ms),
            "workspaceEvidenceBefore": sum_tool_durations(calls, |call| call.duration_ns.workspace_evidence_before, |call| call.workspace_evidence_before_ms),
        },
        "gaps": reasons(&ops.gaps),
    })
}

/// Prerequisite, category, clipped span, cancelled and right-censored.
type BlockingRow<'a> = (&'a str, TurnTimingBlockingCategory, Span, bool, bool);

fn blocking_spans(timing: &TurnTiming, duration: u64) -> Option<(Vec<BlockingRow<'_>>, u64)> {
    let blocking = timing.activity_timeline.as_ref()?.blocking.as_ref()?;
    let rows = blocking
        .intervals
        .iter()
        .map(|interval| {
            let start = interval.start_ns.min(duration);
            let end = interval.end_ns.unwrap_or(duration).clamp(start, duration);
            (
                interval.prerequisite.as_str(),
                interval.category,
                (start, end),
                interval.cancelled,
                interval.end_ns.is_none(),
            )
        })
        .collect();
    Some((rows, blocking.dropped_intervals))
}

pub(super) fn synchronization_wait(timing: &TurnTiming, duration: u64) -> Value {
    let Some((rows, dropped)) = blocking_spans(timing, duration) else {
        return unavailable("blocking_evidence_not_recorded");
    };
    let category = |wanted: TurnTimingBlockingCategory| {
        let selected = rows
            .iter()
            .filter(|row| row.1 == wanted)
            .collect::<Vec<_>>();
        let spans = selected.iter().map(|row| row.2).collect::<Vec<_>>();
        let mut value = summary(&spans);
        value["cancelled"] = json!(selected.iter().filter(|row| row.3).count());
        value["censored"] = json!(selected.iter().filter(|row| row.4).count());
        value
    };
    let all = merged(rows.iter().map(|row| row.2).collect());
    json!({
        "status": MetricStatus::for_coverage(dropped == 0),
        "valueNs": length(&all),
        "lowerBound": dropped != 0,
        "droppedIntervals": dropped,
        "resourceContention": category(TurnTimingBlockingCategory::ResourceContention),
        "dependencyWait": category(TurnTimingBlockingCategory::DependencyWait),
    })
}

pub(super) fn queueing_attribution(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> Value {
    #[derive(Default)]
    struct Row {
        kind: &'static str,
        count: u64,
        sum: u64,
        max: u64,
        spans: Vec<Span>,
        positioned: bool,
        enqueue_wait: Option<u64>,
    }
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    let mut gaps = ops.gaps.clone();
    if let Some((blocking, dropped)) = blocking_spans(timing, duration) {
        if dropped != 0 {
            gaps.insert("blocking_intervals_dropped");
        }
        // Result/interrupt dependency waits are barriers, not queues; they stay
        // in synchronizationWaitTime.dependencyWait.
        for (prerequisite, _, (start, end), _, _) in blocking
            .into_iter()
            .filter(|row| row.1 == TurnTimingBlockingCategory::ResourceContention)
        {
            let row = rows.entry(format!("await:{prerequisite}")).or_insert_with(|| Row {
                kind: "resource_contention",
                positioned: true,
                ..Row::default()
            });
            row.count += 1;
            row.sum = row.sum.saturating_add(end - start);
            row.max = row.max.max(end - start);
            row.spans.push((start, end));
        }
    } else {
        gaps.insert("blocking_evidence_not_recorded");
    }
    let mut tool_row = |name: &str, kind: &'static str, value: Option<u64>, position: Option<Span>| {
        let Some(value) = value.filter(|value| *value > 0) else {
            return;
        };
        let row = rows.entry(name.to_owned()).or_insert_with(|| Row {
            kind,
            positioned: true,
            ..Row::default()
        });
        row.count += 1;
        row.sum = row.sum.saturating_add(value);
        row.max = row.max.max(value);
        match position {
            Some(position) => row.spans.push(position),
            None => row.positioned = false,
        }
    };
    // Keep the legacy row key for consumers but distinguish its enclosing
    // timer from actual workspace resource suspensions recorded above.
    const ADMISSION_ENVELOPE: &str = "tool:parallel_gate";
    for call in &timing.tool_calls {
        tool_row(
            "tool:first_poll",
            "runtime_dispatch",
            call.duration_ns.item_to_first_poll.or_else(|| ns(call.item_to_first_poll_ms)),
            queue_position(span(ns(call.accepted_at_ms), ns(call.first_poll_at_ms)),
                call.duration_ns.item_to_first_poll),
        );
        tool_row(
            ADMISSION_ENVELOPE,
            "first_poll_to_admission_envelope",
            call.duration_ns.parallel_gate_wait.or_else(|| ns(call.parallel_gate_wait_ms)),
            queue_position(span(ns(call.first_poll_at_ms), ns(call.parallel_gate_admitted_at_ms)),
                call.duration_ns.parallel_gate_wait),
        );
        tool_row(
            "tool:authorization_coordination",
            "admission_policy",
            call.duration_ns.authorization_state_coordination
                .or_else(|| ns(call.authorization_state_coordination_ms)),
            None,
        );
    }
    for &(start, end) in &ops.sampling_ready {
        tool_row("sampling:ready_to_dispatch", "runtime_dispatch", Some(end - start), Some((start, end)));
    }
    for request in &timing.model_requests {
        for stages in request.response_queue_timing_by_attempt.values() {
            for (stage, queue) in stages {
                let row = rows.entry(format!("response_queue:{stage}")).or_insert_with(|| Row {
                    kind: "host_event_queue",
                    enqueue_wait: Some(0),
                    ..Row::default()
                });
                row.count = row.count.saturating_add(queue.dequeued_events);
                row.sum = row.sum.saturating_add(queue.queue_residence_ns);
                row.max = row.max.max(queue.max_queue_residence_ns);
                row.enqueue_wait = row
                    .enqueue_wait
                    .map(|wait| wait.saturating_add(queue.enqueue_wait_ns));
            }
        }
    }
    let mut rows = rows
        .into_iter()
        .map(|(source, row)| {
            let union = row.positioned.then(|| length(&merged(row.spans.clone())));
            (source, row, union)
        })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.sum.cmp(&a.1.sum).then(a.0.cmp(&b.0)));
    let omitted = rows.len().saturating_sub(MAX_QUEUE_ROWS);
    // The enclosing admission phase overlaps measured queue sources and
    // can include active preparation. It does not compete with those sources.
    // Pick a positioned source from the retained rows so it is inspectable.
    let dominant = rows
        .iter()
        .take(MAX_QUEUE_ROWS)
        .filter(|(source, _, _)| source != ADMISSION_ENVELOPE)
        .filter_map(|(source, _, union)| Some((union.filter(|union| *union > 0)?, source)))
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(a.1)))
        .map(|(_, source)| source.clone());
    let rows = rows
        .into_iter()
        .take(MAX_QUEUE_ROWS)
        .map(|(source, row, union)| {
            json!({"source": source, "kind": row.kind, "count": row.count, "sumNs": row.sum,
                "unionNs": union, "maxNs": row.max, "enqueueWaitNs": row.enqueue_wait,
                "unionResolution": match source.as_str() {
                    "tool:first_poll" | ADMISSION_ENVELOPE if union.is_some() => Some("millisecond_endpoint_offsets"),
                    _ => None,
                }})
        })
        .collect::<Vec<_>>();
    json!({
        "status": status(&gaps),
        "dominantSource": dominant,
        "rows": rows,
        "omittedRows": omitted,
        "gaps": reasons(&gaps),
    })
}

pub(super) fn concurrency_metrics(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> (Value, Value, Value, Value, Value) {
    let executions = ops.leaf_executions();
    let total_work = length(&executions);
    let active = merged(executions.clone());
    let union = length(&active);
    let (peak, single, multi) = concurrency(&executions);
    let ready = merged(ops.ready_waits());
    let state = status(&ops.gaps);
    let gaps = reasons(&ops.gaps);
    let efficiency = if peak == 0 {
        unavailable("no_recorded_execution")
    } else {
        let speedup = total_work as f64 / union as f64;
        json!({"status": state, "efficiency": speedup / f64::from(peak), "speedup": speedup,
            "peakConcurrency": peak, "workNs": total_work, "activeUnionNs": union,
            "executions": executions.len(), "gaps": gaps})
    };
    let effective = json!({"status": state, "value": ratio(total_work, duration),
        "activeConcurrency": ratio(total_work, union), "workNs": total_work,
        "turnDurationNs": duration, "activeUnionNs": union, "gaps": gaps});
    let exclusive = &timing.exclusive;
    let machine = exclusive
        .model_only_ns
        .saturating_add(exclusive.tool_only_ns)
        .saturating_add(exclusive.model_plus_tool_ns);
    let overlap = json!({"status": state, "ratio": ratio(length(&multi), union),
        "overlappedNs": length(&multi), "activeUnionNs": union,
        "modelToolOverlapRatio": if timing.profile_valid { ratio(exclusive.model_plus_tool_ns, machine) } else { Value::Null },
        "gaps": gaps});
    // A ready operation cannot depend on unfinished work, so overlap is
    // dependency-safe; resource and policy safety stay unverified.
    let sequential = length(&single);
    let overlappable = length(&intersect(&single, &ready));
    let opportunity = json!({"status": state, "ratio": ratio(overlappable, sequential),
        "overlappableNs": overlappable, "sequentialExecutionNs": sequential, "gaps": gaps});
    let serialized = intersect(&ready, &active);
    let serialization = json!({"status": state, "valueNs": length(&serialized), "upperBound": true,
        "parallelGateWaitNs": sum_tool_durations(&timing.tool_calls, |call| call.duration_ns.parallel_gate_wait, |call| call.parallel_gate_wait_ms),
        "gaps": gaps});
    (efficiency, effective, overlap, opportunity, serialization)
}

pub(super) fn idle_gaps(ops: &Operations<'_>, timing: &TurnTiming, exact: bool) -> Value {
    let Some(timeline) = timing.activity_timeline.as_ref().filter(|_| exact) else {
        return unavailable("activity_timeline_not_exact");
    };
    let orchestration = merged(
        timeline
            .intervals
            .iter()
            .filter(|interval| interval.phase == crate::turn_timing::activity::ExclusivePhase::Orchestration.wire_name())
            .map(|interval| (interval.start_ns, interval.end_ns))
            .collect(),
    );
    // A running handler can leave the turn in orchestration; it still progresses work.
    let idle = subtract(
        &intersect(&orchestration, &merged(ops.ready_waits())),
        &merged(ops.leaf_executions()),
    );
    json!({
        "status": status(&ops.gaps),
        "valueNs": length(&idle),
        "gapCount": idle.len(),
        "maxGapNs": idle.iter().map(|(start, end)| end - start).max().unwrap_or(0),
        "orchestrationNs": length(&orchestration),
        "gaps": reasons(&ops.gaps),
    })
}
