//! Scheduler waits, queue attribution and concurrency over ready and active spans.

use codex_protocol::protocol::{TurnTiming, TurnTimingToolCall};
use serde_json::Value;
use serde_json::json;

use super::{
    Operations, Span, intersect, length, merged, ns, reasons, status, summary,
    unavailable,
};
pub(super) use crate::turn_timing::wall_clock::concurrency::concurrency_metrics;
pub(super) use crate::turn_timing::wall_clock::queueing::queueing_attribution;
pub(super) use crate::turn_timing::wall_clock::synchronization_wait::synchronization_wait;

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

pub(super) fn sum_tool_durations(
    calls: &[TurnTimingToolCall], precise: impl Fn(&TurnTimingToolCall) -> Option<u64>,
    ms: impl Fn(&TurnTimingToolCall) -> Option<u64>,
) -> u64 {
    calls.iter().filter_map(|call| precise(call).or_else(|| ns(ms(call))))
        .fold(0u64, u64::saturating_add)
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
