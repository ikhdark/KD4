//! Derives how long a turn ran before material progress.

use codex_protocol::protocol::TurnTiming;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::ToolDispatchOutcome;
use crate::turn_timing::tools::ToolActionClass;
use crate::turn_timing::tools::tool_action_class;
use crate::turn_timing::wall_clock::MetricStatus;
use crate::turn_timing::wall_clock::ns;
use crate::turn_timing::wall_clock::ratio;
use crate::turn_timing::wall_clock::unavailable;

pub(in crate::turn_timing::wall_clock) fn material_progress(timing: &TurnTiming, duration: u64, complete: bool) -> (Value, Value, Value) {
    let mut events = Vec::new();
    if let Some(at) = ns(timing.milestones.first_successful_domain_action_ms) {
        events.push((at, "successful_domain_tool"));
    }
    for call in &timing.tool_calls {
        if tool_action_class(&call.tool_name) == ToolActionClass::Domain
            && call.outcome.as_deref() == Some(ToolDispatchOutcome::Success.as_str())
            && let Some(at) = ns(call
                .handler_exit_at_ms
                .or(call.output_collected_at_ms)
                .or(call.delivered_at_ms))
        {
            events.push((at, "successful_domain_tool"));
        }
    }
    if let Some(tail) = timing
        .final_answer
        .as_ref()
        .and_then(|answer| answer.tail.as_ref())
        .filter(|tail| tail.answer_origin.is_some())
    {
        if let Some(at) = ns(tail.first_content_host_ms) {
            events.push((at, "accepted_final_first_content"));
        }
        if let Some(at) = ns(tail.full_content_host_ms) {
            events.push((at, "accepted_final_full_content"));
        }
    }
    let (Some(first), Some(last)) = (
        events.iter().min_by_key(|event| event.0),
        events.iter().max_by_key(|event| event.0),
    ) else {
        let missing = unavailable(if complete {
            "no_material_progress_observed"
        } else {
            "incomplete_tool_inventory"
        });
        return (missing.clone(), missing.clone(), missing);
    };
    // Without the omitted tool endpoints these extrema are directional bounds,
    // not an exact account of when useful work stopped.
    if !complete {
        return (
            json!({"status": MetricStatus::Partial, "valueNs": first.0, "event": first.1,
                "upperBound": true, "gaps": ["incomplete_tool_inventory"]}),
            json!({"status": MetricStatus::Partial, "valueNs": last.0, "event": last.1,
                "shareOfTurn": ratio(last.0.min(duration), duration),
                "lowerBound": true, "gaps": ["incomplete_tool_inventory"]}),
            json!({"status": MetricStatus::Partial, "valueNs": duration.saturating_sub(last.0),
                "finalizationNs": timing.exclusive.finalization_ns,
                "upperBound": true, "gaps": ["incomplete_tool_inventory"]}),
        );
    }
    (
        json!({"status": MetricStatus::Available, "valueNs": first.0, "event": first.1}),
        json!({"status": MetricStatus::Available, "valueNs": last.0, "event": last.1,
            "shareOfTurn": ratio(last.0.min(duration), duration)}),
        json!({"status": MetricStatus::Available, "valueNs": duration.saturating_sub(last.0),
            "finalizationNs": timing.exclusive.finalization_ns}),
    )
}
