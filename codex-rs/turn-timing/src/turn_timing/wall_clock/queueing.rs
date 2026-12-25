//! Attributes queue time to the work that was ahead.

use std::collections::BTreeMap;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::timing::TurnTimingBlockingCategory;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::wall_clock::Operations;
use crate::turn_timing::wall_clock::Span;
use crate::turn_timing::wall_clock::length;
use crate::turn_timing::wall_clock::merged;
use crate::turn_timing::wall_clock::ns;
use crate::turn_timing::wall_clock::reasons;
use crate::turn_timing::wall_clock::span;
use crate::turn_timing::wall_clock::status;
use crate::turn_timing::wall_clock::synchronization_wait::blocking_spans;

const MAX_QUEUE_ROWS: usize = 32;

/// Do not claim a zero positioned union for a positive measured wait whose
/// endpoint offsets both rounded to the same millisecond.
fn queue_position(position: Option<Span>, precise: Option<u64>) -> Option<Span> {
    position.filter(|&(start, end)| start != end || precise.is_none_or(|duration| duration == 0))
}

pub(in crate::turn_timing::wall_clock) fn queueing_attribution(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> Value {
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
