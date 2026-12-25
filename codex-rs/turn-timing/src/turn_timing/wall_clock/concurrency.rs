//! Derives how much tool work overlapped.

use codex_protocol::protocol::TurnTiming;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::wall_clock::Operations;
use crate::turn_timing::wall_clock::Span;
use crate::turn_timing::wall_clock::intersect;
use crate::turn_timing::wall_clock::length;
use crate::turn_timing::wall_clock::merged;
use crate::turn_timing::wall_clock::ratio;
use crate::turn_timing::wall_clock::reasons;
use crate::turn_timing::wall_clock::scheduling::sum_tool_durations;
use crate::turn_timing::wall_clock::status;
use crate::turn_timing::wall_clock::unavailable;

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

pub(in crate::turn_timing::wall_clock) fn concurrency_metrics(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> (Value, Value, Value, Value, Value) {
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
