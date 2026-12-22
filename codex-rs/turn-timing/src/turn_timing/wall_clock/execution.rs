//! Execution latency by class, process startup, material progress and delegation.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use codex_protocol::protocol::{TurnTiming, TurnTimingToolCallSource};
use serde_json::Value;
use serde_json::json;

use super::{
    Inputs, Operations, intersect, length, merged, ns, ratio, reasons, span, status, summary,
    MetricStatus, unavailable,
};
use crate::turn_timing::tools::{ToolActionClass, tool_action_class};
use crate::turn_timing::{CausalAgentKind, ToolDispatchOutcome};

const MAX_CLASS_ROWS: usize = 32;
const MAX_DELEGATION_ROWS: usize = 64;
const MAX_CLASS_NAME_BYTES: usize = 96;

fn class_name(name: &str) -> String {
    use sha2::{Digest, Sha256};
    if name.len() <= MAX_CLASS_NAME_BYTES {
        return format!("tool:{name}");
    }
    // A different namespace prevents collisions with unabridged labels.
    format!("tool-sha256:{}", hex::encode(Sha256::digest(name.as_bytes())))
}

pub(super) fn execution_latency(ops: &Operations<'_>, duration: u64, exclusive: bool) -> Value {
    #[derive(Default)]
    struct Class {
        count: u64,
        total: u64,
        max: u64,
    }
    let mut classes: BTreeMap<String, Class> = BTreeMap::new();
    let mut observe = |name: String, value: u64| {
        let class = classes.entry(name).or_default();
        class.count += 1;
        class.total = class.total.saturating_add(value);
        class.max = class.max.max(value);
    };
    for (_, (start, end)) in &ops.models {
        observe("model_request".to_owned(), end - start);
    }
    for operation in &ops.tools {
        let Some((start, end)) = operation.envelope else {
            continue;
        };
        let value = if exclusive {
            let nested = intersect(&merged(operation.children.clone()), &[(start, end)]);
            (end - start).saturating_sub(length(&nested))
        } else {
            end - start
        };
        observe(format!("tool:{}", operation.call.tool_name), value);
    }
    let mut rows = classes.into_iter().collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total.cmp(&a.1.total).then(a.0.cmp(&b.0)));
    let omitted = rows.split_off(rows.len().min(MAX_CLASS_ROWS));
    let other = omitted.iter().fold(Class::default(), |mut other, (_, class)| {
        other.count += class.count;
        other.total = other.total.saturating_add(class.total);
        other.max = other.max.max(class.max);
        other
    });
    let mut rows = rows
        .into_iter()
        .map(|(name, class)| {
            let label = name.strip_prefix("tool:").map(class_name).unwrap_or(name);
            let mut row = json!({"class": label, "count": class.count, "totalNs": class.total, "maxNs": class.max});
            if label.starts_with("tool-sha256:") {
                row["classTruncated"] = json!(true);
            }
            row
        })
        .collect::<Vec<_>>();
    if !omitted.is_empty() {
        rows.push(json!({"class": "other", "classes": omitted.len(), "count": other.count,
            "totalNs": other.total, "maxNs": other.max}));
    }
    let top_level = ops
        .models
        .iter()
        .map(|(_, envelope)| *envelope)
        .chain(
            ops.tools
                .iter()
                .filter(|operation| operation.call.source == TurnTimingToolCallSource::Direct)
                .filter_map(|operation| operation.envelope),
        )
        .collect::<Vec<_>>();
    let covered = length(&merged(top_level));
    let turn = if exclusive { duration.saturating_sub(covered) } else { duration };
    json!({
        "status": status(&ops.gaps),
        "turnNs": turn,
        "classes": rows,
        "gaps": reasons(&ops.gaps),
    })
}

pub(super) fn initialization_burden(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> Value {
    let launches = ops
        .tools
        .iter()
        .filter_map(|operation| {
            span(ns(operation.call.handler_entry_at_ms), ns(operation.call.process_spawned_at_ms))
                .map(|(start, end)| (start.min(duration), end.min(duration)))
        })
        .collect::<Vec<_>>();
    let launch_union = length(&merged(launches.clone()));
    let local = &timing.local;
    let components = [
        local.startup_prewarm_wait_union_ns,
        local.executor_readiness_wait_union_ns,
        local.router_build_union_ns,
        launch_union,
    ];
    json!({
        "status": status(&ops.gaps),
        "boundsNs": {
            "lower": components.iter().copied().max().unwrap_or(0),
            "upper": components.iter().copied().fold(0u64, u64::saturating_add),
        },
        "componentsNs": {
            "startupPrewarmWait": local.startup_prewarm_wait_union_ns,
            "executorReadinessWait": local.executor_readiness_wait_union_ns,
            "routerBuild": local.router_build_union_ns,
            "toolProcessLaunchUnion": launch_union,
        },
        "toolProcessLaunch": summary(&launches),
        "gaps": reasons(&ops.gaps),
    })
}

pub(super) fn material_progress(timing: &TurnTiming, duration: u64, complete: bool) -> (Value, Value, Value) {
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

pub(super) fn delegation(ops: &Operations<'_>, timing: &TurnTiming, inputs: &Inputs<'_>) -> Value {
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
