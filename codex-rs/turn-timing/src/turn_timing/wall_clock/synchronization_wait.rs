//! Derives time spent on instrumented awaits.

use codex_protocol::protocol::TurnTiming;
use codex_protocol::timing::TurnTimingBlockingCategory;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::wall_clock::MetricStatus;
use crate::turn_timing::wall_clock::Span;
use crate::turn_timing::wall_clock::length;
use crate::turn_timing::wall_clock::merged;
use crate::turn_timing::wall_clock::summary;
use crate::turn_timing::wall_clock::unavailable;

/// Prerequisite, category, clipped span, cancelled and right-censored.
type BlockingRow<'a> = (&'a str, TurnTimingBlockingCategory, Span, bool, bool);

pub(super) fn blocking_spans(timing: &TurnTiming, duration: u64) -> Option<(Vec<BlockingRow<'_>>, u64)> {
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

pub(in crate::turn_timing::wall_clock) fn synchronization_wait(timing: &TurnTiming, duration: u64) -> Value {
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
