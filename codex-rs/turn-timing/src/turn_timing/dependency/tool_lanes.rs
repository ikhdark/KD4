//! Builds one lane per accepted tool execution.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::timing::TurnTimingDependencyNodeKind as Kind;

use super::Lane;
use super::Span;
use super::inputs::Inputs;
use super::inputs::handler_lifecycle_is_partial;
use super::inputs::handler_spans;
use super::merge_spans;
use super::ns;

pub(super) fn tool_lanes(
    timing: &TurnTiming,
    timeline: &codex_protocol::timing::TurnTimingTimeline,
    reasons: &mut BTreeSet<&str>,
    inputs: &Inputs<'_>,
    lanes: &mut BTreeMap<String, Lane>,
) -> Vec<(u64, u64)> {
    let mut waits = BTreeMap::<&str, Vec<Span>>::new();
    if let Some(blocking) = &timeline.blocking {
        for interval in &blocking.intervals {
            // Do not turn a right-censored interval into a closed await.
            if let Some(end) = interval.end_ns.filter(|end| interval.start_ns < *end) {
                waits.entry(interval.dependent.as_str()).or_default().push((interval.start_ns, end));
            }
        }
    }
    let sampling_waits = merge_spans(waits.remove("sampling").unwrap_or_default());
    for call in &timing.tool_calls {
        let release = inputs.delivered_release(call);
        let endpoint = release.or_else(|| inputs.tool_owner_end(call));
        let (Some(start), Some(end)) = (ns(call.accepted_at_ms), ns(endpoint)) else {
            reasons.insert("missing_tool_endpoint");
            continue;
        };
        let id = call.execution_id.0.clone();
        if id.is_empty() || start > end || end > timeline.duration_ns {
            reasons.insert("ambiguous_or_invalid_tool_span");
            continue;
        }
        let clip = |(a, b): Span| (a.max(start) < b.min(end)).then_some((a.max(start), b.min(end)));
        if handler_lifecycle_is_partial(timing, call) {
            reasons.insert("tool_handler_lifecycle_truncated");
        }
        let handler = match handler_spans(call) {
            Some(spans) => spans.into_iter().filter_map(clip).collect::<Vec<_>>(),
            None => {
                reasons.insert("missing_or_ambiguous_tool_handler_span");
                Vec::new()
            }
        };
        let dispatch_wait = ns(call.first_poll_at_ms)
            .filter(|&poll| ns(call.handler_entry_at_ms).is_none_or(|entry| poll <= entry))
            .map(|poll| (start, poll));
        let waits = merge_spans(waits.get(id.as_str()).into_iter().flatten().copied()
            .chain(dispatch_wait).filter_map(clip).collect());
        let cuts = handler.iter().chain(&waits).flat_map(|&(a, b)| [a, b])
            .chain([start, end]).collect();
        if lanes.insert(id, Lane {
            kind: Kind::Tool, start, end, request: None, cuts, releases: BTreeSet::new(),
            prerequisites: BTreeSet::new(), handler, waits, owner_end: release.is_none(),
        }).is_some() { reasons.insert("ambiguous_tool_identity"); }
    }
    sampling_waits
}
