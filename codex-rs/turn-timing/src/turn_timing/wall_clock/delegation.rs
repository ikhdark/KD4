//! Derives worker spawn overhead against the parent's join wait.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use codex_protocol::protocol::TurnTiming;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::CausalAgentKind;
use crate::turn_timing::wall_clock::Inputs;
use crate::turn_timing::wall_clock::MetricStatus;
use crate::turn_timing::wall_clock::Operations;
use crate::turn_timing::wall_clock::length;
use crate::turn_timing::wall_clock::merged;
use crate::turn_timing::wall_clock::ns;
use crate::turn_timing::wall_clock::reasons;
use crate::turn_timing::wall_clock::status;

const MAX_DELEGATION_ROWS: usize = 64;

pub(in crate::turn_timing::wall_clock) fn delegation(ops: &Operations<'_>, timing: &TurnTiming, inputs: &Inputs<'_>) -> Value {
    let unavailable = |reason: &str| json!({
        "status": MetricStatus::Unavailable, "children": null, "joined": null,
        "unmatchedJoinObservations": null, "rows": [], "gaps": [reason],
    });
    let Some(agents) = timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence.get("causalAgents"))
    else {
        return unavailable("causal_agent_inventory_not_recorded");
    };
    let Some(observations) = agents["rows"].as_array() else {
        return unavailable("invalid_causal_agent_inventory");
    };
    let envelopes = ops.tools.iter().map(|operation|
        (operation.call.execution_id.0.as_str(), operation.envelope)).collect::<HashMap<_, _>>();
    let envelope = |execution: &str| {
        inputs.tool(execution)?;
        envelopes.get(execution).copied().flatten()
    };
    let mut spawns = BTreeMap::new();
    let mut joins = BTreeMap::<&str, Vec<(&str, u64)>>::new();
    let mut gaps = BTreeSet::new();
    if agents["complete"] != true {
        gaps.insert("incomplete_causal_agent_inventory");
    }
    for row in observations {
        let (Some(child), Some(execution), Some(at)) = (
            row["childSession"].as_str(), row["executionId"].as_str(), ns(row["atMs"].as_u64()),
        ) else {
            gaps.insert("invalid_causal_agent_observation");
            continue;
        };
        match row["kind"].as_str().and_then(CausalAgentKind::from_wire) {
            Some(CausalAgentKind::Spawn) => {
                spawns.entry(child).and_modify(|spawn| *spawn = None).or_insert(Some((execution, at)));
            }
            Some(CausalAgentKind::Join) => joins.entry(child).or_default().push((execution, at)),
            None => { gaps.insert("invalid_causal_agent_observation"); }
        }
    }
    let mut totals = [Some(0u64); 4];
    let add = |total: &mut Option<u64>, value: Option<u64>| {
        *total = total.zip(value).map(|(total, value)| total.saturating_add(value));
    };
    let mut spawn_spans = Vec::new();
    let mut selected_join_spans = Vec::new();
    let mut joined = 0usize;
    let mut rows = Vec::new();
    for (child, spawn) in &spawns {
        let Some((spawn_execution, spawn_at)) = *spawn else {
            gaps.insert("ambiguous_causal_agent_spawn");
            add(&mut totals[0], None);
            rows.push(json!({"childSession": child, "joined": null, "spawnOverheadNs": null}));
            continue;
        };
        let spawn_span = envelope(spawn_execution)
            .filter(|(start, end)| *start <= spawn_at && spawn_at <= *end);
        let overhead = spawn_span.map(|(start, end)| end - start);
        spawn_spans.extend(spawn_span);
        add(&mut totals[0], overhead);
        if overhead.is_none() {
            gaps.insert("delegation_tool_endpoint_missing_or_invalid");
        }

        let mut selected: Option<(&str, u64)> = None;
        let mut ambiguous = false;
        for &(execution, at) in joins.get(child).into_iter().flatten() {
            if at < spawn_at { continue; }
            match selected {
                Some((_, earlier)) if earlier < at => {}
                Some((chosen, earlier)) if earlier == at => { ambiguous |= chosen != execution; }
                _ => {
                    selected = Some((execution, at));
                    ambiguous = false;
                }
            }
        }
        let Some((join_execution, join_at)) = selected else {
            rows.push(json!({"childSession": child, "spawnAtNs": spawn_at, "joined": false,
                "spawnOverheadNs": overhead}));
            continue;
        };
        joined += 1;
        let delegated = join_at - spawn_at;
        let selected_join_span = (!ambiguous).then(|| envelope(join_execution)).flatten()
            .filter(|(start, end)| *start <= join_at && join_at <= *end)
            .map(|(start, _)| (start.max(spawn_at), join_at));
        selected_join_spans.extend(selected_join_span);
        let selected_join = selected_join_span.map(|(start, end)| end - start);
        let outside_join = selected_join.map(|span| delegated - span);
        let break_even = overhead.zip(selected_join).map(|(overhead, span)| overhead.saturating_add(span));
        if ambiguous {
            gaps.insert("ambiguous_causal_agent_join");
        } else if selected_join.is_none() {
            gaps.insert("delegation_tool_endpoint_missing_or_invalid");
        }
        for (total, value) in totals[1..].iter_mut().zip([selected_join, outside_join, break_even]) {
            add(total, value);
        }
        rows.push(json!({"childSession": child, "spawnAtNs": spawn_at, "joinAtNs": join_at,
            "joined": true, "spawnOverheadNs": overhead, "delegatedSpanNs": delegated,
            "selectedJoinEnvelopeNs": selected_join, "outsideSelectedJoinEnvelopeNs": outside_join,
            "parentBlockedNs": selected_join, "parentConcurrentNs": outside_join,
            "breakEvenLatencyNs": break_even}));
    }
    let mut unmatched_join_observations = 0usize;
    for (child, child_joins) in &joins {
        let (spawn_at, reason) = match spawns.get(child) {
            Some(Some((_, at))) => (Some(*at), "join_precedes_retained_spawn"),
            Some(None) => (None, "ambiguous_causal_agent_spawn"),
            None => (None, "spawn_not_retained_in_current_capture"),
        };
        let unmatched = child_joins.iter()
            .filter(|(_, at)| spawn_at.is_none_or(|spawn| *at < spawn))
            .map(|(execution, at)| json!({"executionId": execution, "atNs": at}))
            .collect::<Vec<_>>();
        if unmatched.is_empty() { continue; }
        gaps.insert(reason);
        unmatched_join_observations += unmatched.len();
        // This child was observed joining; no native span from spawn to
        // join is available, so do not guess overlap, overhead or savings.
        rows.push(json!({"childSession": child, "joined": true, "status": MetricStatus::Partial,
            "gaps": [reason], "joinObservations": unmatched,
            "delegatedSpanNs": null, "spawnOverheadNs": null, "breakEvenLatencyNs": null}));
    }
    let omitted = rows.len().saturating_sub(MAX_DELEGATION_ROWS);
    rows.truncate(MAX_DELEGATION_ROWS);
    let observed_spawn_sum = length(&spawn_spans);
    let spawn_union = length(&merged(spawn_spans.clone()));
    let join_union = length(&merged(selected_join_spans.clone()));
    spawn_spans.extend(selected_join_spans);
    json!({
        "status": status(&gaps),
        "gaps": reasons(&gaps),
        "children": spawns.len(),
        "joined": joined,
        "unmatchedJoinObservations": unmatched_join_observations,
        "countsBasis": "retained_current_capture_spawns_and_matched_joins",
        "totalsBasis": "per_child_sums_shared_executions_count_per_child",
        "joinEnvelopeBasis": "selected_join_tool_acceptance_clipped_to_spawn_through_observed_join_not_measured_blocking",
        "outsideJoinEnvelopeBasis": "may_include_other_waits_or_idle_time_not_productive_concurrency",
        "breakEvenBasis": "per_joined_child_spawn_overhead_plus_selected_join_envelope_not_savings",
        "legacyAliases": {"parentBlocked": "selectedJoinEnvelope", "parentConcurrent": "outsideSelectedJoinEnvelope"},
        "observedSpawnOverheadSumNs": observed_spawn_sum,
        "totalsNs": {"spawnOverhead": totals[0], "selectedJoinEnvelope": totals[1],
            "outsideSelectedJoinEnvelope": totals[2], "breakEvenLatency": totals[3],
            "parentBlocked": totals[1], "parentConcurrent": totals[2]},
        "parentElapsedUnionsNs": {"spawnOverhead": spawn_union, "selectedJoinEnvelope": join_union,
            "spawnOrSelectedJoinEnvelope": length(&merged(spawn_spans)), "lowerBound": !gaps.is_empty()},
        "rows": rows,
        "omittedRows": omitted,
        "childWorkComparison": {"status": MetricStatus::RequiresChildCapture},
    })
}
