//! Segmented owner-recorded dependencies. A streamed prefix releases a tool,
//! not the rest of its model request. This projection never changes scheduling.

use std::collections::{BTreeMap, BTreeSet};

use codex_protocol::protocol::{TurnTiming, TurnTimingToolCallSource};
use codex_protocol::timing::{TurnTimingDependencyGraph, TurnTimingDependencyNodeKind as Kind};
use serde_json::Value;

use super::CausalAgentKind;
use super::labels::{DependencyRelation, ParentJoinBasis};

mod inputs;
mod projection;

use inputs::nested_key;
pub(super) use inputs::{Attempt, Inputs, handler_lifecycle_is_partial, handler_spans};
use projection::{RetainedNodes, check_connectivity, insert_handoffs, project_lanes};

const MAX_NODES: usize = 8192;
const MAX_EDGES: usize = 32768;
const RETENTION_EXCEEDED: &str = "dependency_graph_retention_exceeded";

const NS_PER_MS: u64 = 1_000_000;

pub(super) fn ns(ms: Option<u64>) -> Option<u64> {
    ms.and_then(|ms| ms.checked_mul(NS_PER_MS))
}

pub(super) type Span = (u64, u64);

struct ParentJoin<'a> {
    child: &'a str,
    suspended: u64,
    resumed: u64,
}

struct Lane {
    kind: Kind,
    start: u64,
    end: u64,
    request: Option<String>,
    cuts: BTreeSet<u64>,
    releases: BTreeSet<u64>,
    prerequisites: BTreeSet<String>,
    handler: Vec<Span>,
    waits: Vec<Span>,
    /// The end is the tool owner's typed cessation, not a delivery/release.
    owner_end: bool,
}

impl Lane {
    fn release(&mut self, id: &str, at: u64) -> Option<String> {
        if !(self.start..=self.end).contains(&at) { return None; }
        self.cuts.insert(at);
        self.releases.insert(at);
        Some(format!("{id}:at-{at}"))
    }
}

/// Shared turn-clock projection. Empty or inverted spans contribute no work.
pub(super) fn merge_spans(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(start, end)| start < end);
    spans.sort_unstable();
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut().filter(|last| span.0 <= last.1) {
            last.1 = last.1.max(span.1);
        } else {
            merged.push(span);
        }
    }
    merged
}

pub(super) fn request_inventory_complete(timing: &TurnTiming, generations: impl Iterator<Item = u32>) -> bool {
    timing.model_request_history_truncated == Some(false)
        && generations.eq(0..timing.counters.logical_generation_count)
        && timing.counters.saturation_count == 0
}

pub(super) fn tool_inventory_complete(timing: &TurnTiming) -> bool {
    timing.tool_closure.has_complete_coverage()
        && timing.tool_call_timing_overflow == 0
        && timing.tool_calls.len() == timing.tool_closure.accepted_count as usize
}

fn covers(spans: &[Span], start: u64, end: u64) -> bool {
    let index = spans.partition_point(|span| span.1 <= start);
    spans.get(index).is_some_and(|span| span.0 <= start && end <= span.1)
}

#[derive(Default)]
struct LaneDependencies<'a> {
    emitted: BTreeSet<&'a str>,
    edge_count: usize,
    exceeded: bool,
}

impl<'a> LaneDependencies<'a> {
    fn retain_unique(&mut self, edges: &mut BTreeSet<String>, edge: String) {
        // A raw observation can be duplicated or unbound. Count only distinct
        // inputs to each projected dispatch/end node. Native generation and
        // tool-execution IDs are disjoint and contain no colon suffixes, so
        // these edges survive projection; a handoff adds, never removes, an edge.
        if self.exceeded || edges.contains(&edge) { return; }
        if self.edge_count == MAX_EDGES {
            self.exceeded = true;
        } else {
            self.edge_count += 1;
            edges.insert(edge);
        }
    }

    fn bind(
        &mut self, lanes: &mut BTreeMap<String, Lane>, reasons: &mut BTreeSet<&'static str>,
        dependent: &'a str, prerequisite: &str, relation: DependencyRelation,
        fork_not_after: Option<u64>,
    ) {
        let release = match relation {
            DependencyRelation::EmittedBy | DependencyRelation::NestedEmittedBy => {
                let at = lanes.get(dependent).map(|lane| lane.start.min(fork_not_after.unwrap_or(u64::MAX)));
                let point = at.and_then(|at| lanes.get_mut(prerequisite)
                    .and_then(|lane| lane.release(prerequisite, at)));
                if point.is_none() { reasons.insert("missing_prefix_release_endpoint"); }
                self.emitted.insert(dependent);
                point
            }
            DependencyRelation::ConsumesToolResult | DependencyRelation::NestedConsumesToolResult => {
                // Owner cessation can close a work envelope, not release a
                // result to the continuation. The consumer stays incomplete.
                let input = lanes.get(prerequisite).filter(|lane| lane.kind == Kind::Tool && !lane.owner_end);
                input.zip(lanes.get(dependent)).and_then(|(input, consumer)| {
                    if input.end > consumer.start {
                        // A cell can resume on a local deadline before the
                        // native result is released by the core adapter.
                        reasons.insert("dependency_precedes_prerequisite_completion");
                        return None;
                    }
                    Some(format!("{prerequisite}:end"))
                })
            }
            DependencyRelation::ContinuesGeneration => {
                lanes.get(prerequisite).map(|_| format!("{prerequisite}:end"))
            }
            DependencyRelation::Awaits => return,
        };
        if let (Some(release), Some(lane)) = (release, lanes.get_mut(dependent)) {
            self.retain_unique(&mut lane.prerequisites, release);
        } else { reasons.insert("unbound_dependency_identity"); }
    }
}

pub(super) fn snapshot(timing: &TurnTiming) -> Option<TurnTimingDependencyGraph> {
    let timeline = timing.activity_timeline.as_ref()?;
    if timeline.tail_unknown { return None; }
    let mut reasons = BTreeSet::new();
    let inputs = Inputs::new(timing);
    if !timing.profile_valid || !timeline.coverage_complete || timeline.version != 1
        || timeline.duration_ns != timing.inclusive_duration_ns
        || timeline.clock_domain_id.is_none() || timeline.dropped_intervals != 0
        || timeline.open_process_count != 0
    {
        reasons.insert("incomplete_clock_or_activity_coverage");
    }
    // Stream retries record one row per physical attempt under their
    // generation's index. Bind each generation to its rows
    // in record order instead of comparing rows with logical generations.
    let mut generations = BTreeMap::<u32, Vec<&codex_protocol::protocol::TurnTimingModelRequest>>::new();
    let mut request_ids = BTreeSet::new();
    for request in &timing.model_requests {
        generations.entry(request.generation_index).or_default().push(request);
        if let Some(id) = request.sampling_request_id.as_deref().filter(|id| !id.is_empty())
            && !request_ids.insert(id)
        {
            reasons.insert("ambiguous_request_identity");
        }
    }
    if !request_inventory_complete(timing, generations.keys().copied())
        || timing.model_requests.windows(2).any(|pair| pair[1].generation_index < pair[0].generation_index)
    {
        reasons.insert("incomplete_request_inventory");
    }
    if !tool_inventory_complete(timing) {
        reasons.insert("incomplete_tool_inventory");
    }
    let mut lanes = BTreeMap::new();
    let mut retry_attempts = BTreeMap::<String, Vec<Attempt<'_>>>::new();
    for (index, (generation, attempts)) in generations.iter().enumerate() {
        let id = super::generation_id(*generation);
        let bounds = attempts.iter().map(|request| Some((
            ns(request.dispatch_ms)?, ns(inputs.request_end(request))?
        ))).collect::<Option<Vec<_>>>();
        let Some(bounds) = bounds else {
            reasons.insert("missing_request_endpoint");
            continue;
        };
        let physical = attempts.iter().map(|request| inputs.model_attempts(request))
            .collect::<Option<Vec<_>>>();
        let Some(by_request) = physical else {
            reasons.insert("missing_or_ambiguous_physical_attempt_span");
            continue;
        };
        if attempts.iter().any(|attempt| attempt.sampling_request_id.as_deref().is_none_or(str::is_empty)) {
            reasons.insert("missing_request_identity");
        }
        if bounds.iter().zip(&by_request).any(|(&(start, end), physical)|
            start > end || end > timeline.duration_ns
                || physical.last().is_none_or(|attempt| attempt.end > end))
            || bounds.windows(2).any(|pair| pair[0].1 > pair[1].0)
        {
            reasons.insert("ambiguous_or_invalid_request_span");
            continue;
        }
        let start = bounds[0].0;
        let end = bounds[bounds.len() - 1].1;
        let physical = by_request.into_iter().flatten().collect::<Vec<_>>();
        let cuts = physical.iter().flat_map(|attempt| [attempt.start, attempt.end])
            .chain([start, end]).collect();
        let row = Lane {
            kind: Kind::Model, start, end, request: attempts[0].sampling_request_id.clone(),
            cuts, releases: BTreeSet::new(),
            prerequisites: if index == 0 { BTreeSet::from(["start".into()]) } else { BTreeSet::new() },
            handler: Vec::new(), waits: Vec::new(),
            owner_end: physical.len() == 1 && physical[0].owner_end,
        };
        if physical.len() > 1 || physical[0].end != end {
            retry_attempts.insert(id.clone(), physical);
        }
        if lanes.insert(id, row).is_some() {
            reasons.insert("ambiguous_or_invalid_request_span");
        }
    }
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

    let mut parent_joins = BTreeMap::<&str, Vec<ParentJoin<'_>>>::new();
    let mut joined_children = BTreeSet::new();
    for child in timing.tool_calls.iter().filter(|call| call.source == TurnTimingToolCallSource::CodeMode) {
        let Some(row) = nested_key(child).and_then(|key| inputs.parent_joins.get(&key).copied().flatten()) else {
            continue;
        };
        if inputs.nested_row(child).is_some_and(|row| row.get("parentJoinGap").is_some()) {
            reasons.insert(super::NestedParentGap::Ambiguous.as_str());
            continue;
        }
        let Some(parent) = inputs.nested_parent(child, false) else { continue; };
        let Some((outer, inner)) = lanes.get(&parent.execution_id.0).zip(lanes.get(&child.execution_id.0)) else {
            continue;
        };
        let (Some(suspended), Some(resumed)) =
            (row["suspendedAtNs"].as_u64(), row["resumedAtNs"].as_u64())
        else { continue; };
        if row["basis"].as_str().and_then(ParentJoinBasis::from_wire).is_none()
            || row["parentExecutionId"].as_str() != Some(parent.execution_id.0.as_str())
            || outer.owner_end || inner.owner_end
            || !(outer.start <= suspended && suspended < resumed)
        {
            continue;
        }
        let relay_at = inputs.exact_relay_delivery(timing, parent);
        let child_released_at = inputs.nested_row(child)
            .and_then(|row| row["releasedAtNs"].as_u64())
            .filter(|at| *at / NS_PER_MS * NS_PER_MS == inner.end);
        // Legacy millisecond stamps are lower edges of buckets. A legacy
        // relay before the exact resume, or a legacy child release at/before
        // resume in the same bucket, does not establish order on its own.
        if relay_at.is_none() && outer.end < resumed
            && resumed - outer.end < NS_PER_MS
            || child_released_at.is_none() && inner.end <= resumed
                && resumed - inner.end < NS_PER_MS
        {
            reasons.insert("nested_parent_join_endpoint_precision_unavailable");
            continue;
        }
        let delivery = relay_at.unwrap_or(outer.end);
        let release = child_released_at.unwrap_or(inner.end);
        if !(release <= resumed && resumed <= delivery && delivery <= timeline.duration_ns) {
            continue;
        }
        let parent_id = parent.execution_id.0.as_str();
        let child_id = child.execution_id.0.as_str();
        if resumed > outer.end {
            // A precise owner observation, not a guessed end-of-bucket,
            // makes room for the resume node in this parent's tool lane.
            let Some(lane) = lanes.get_mut(parent_id) else { continue; };
            lane.cuts.insert(delivery);
            lane.end = delivery;
        }
        parent_joins.entry(parent_id).or_default().push(ParentJoin { child: child_id, suspended, resumed });
        joined_children.insert(child_id);
    }
    // One runtime thread waits for one delivery at a time.
    parent_joins.retain(|_, joins| {
        joins.sort_unstable_by_key(|join| join.suspended);
        let disjoint = joins.windows(2).all(|pair| pair[0].resumed <= pair[1].suspended);
        if !disjoint { reasons.insert(super::NestedParentGap::Ambiguous.as_str()); }
        disjoint
    });
    // Earlier children linked by exact runtime predecessor edges are also
    // joined transitively. Parallel siblings without proof stay unqualified.
    let mut pending = joined_children.iter().copied().collect::<Vec<_>>();
    while let Some(child_id) = pending.pop() {
        let Some(child) = inputs.tool(child_id) else { continue; };
        let Some(cell) = child.parent_cell_id.as_deref() else { continue; };
        let Some(predecessors) = inputs.nested_row(child).and_then(|row| row["predecessors"].as_array()) else {
            continue;
        };
        for prior in predecessors.iter().filter_map(Value::as_str) {
            if let Some(prior) = inputs.nested_calls.get(&(cell, prior)).copied().flatten()
                && joined_children.insert(prior.execution_id.0.as_str())
            {
                pending.push(prior.execution_id.0.as_str());
            }
        }
    }

    let mut dependencies = LaneDependencies::default();
    if let Some(blocking) = &timeline.blocking {
        if blocking.dropped_dependencies != 0 || blocking.dropped_intervals != 0 {
            reasons.insert("dropped_dependency_evidence");
        }
        for edge in &blocking.dependencies {
            if let Some(relation) = DependencyRelation::from_wire(&edge.relation) {
                dependencies.bind(&mut lanes, &mut reasons, &edge.dependent, &edge.prerequisite, relation, None);
            }
        }
        let nested = timing.measurement_evidence.as_ref().map(|evidence| &evidence["nestedDependencies"]);
        if nested.is_some_and(|packet| packet["complete"] != true) {
            reasons.insert("nested_dependency_capture_dropped");
        }
        for call in timing.tool_calls.iter().filter(|call| call.source == TurnTimingToolCallSource::CodeMode) {
            let row = inputs.nested_row(call);
            // Unknown result inputs do not make the emitting cell unknown.
            let predecessors = row.and_then(|row| row["predecessors"].as_array());
            if predecessors.is_none() { reasons.insert("nested_async_dependencies_not_recorded"); }
            let child_lane = lanes.get(&call.execution_id.0);
            let parent = inputs.nested_parent(call, false);
            if !joined_children.contains(call.execution_id.0.as_str()) {
                reasons.insert(inputs.missing_join_reason(call, parent));
            }
            let parent = parent
                .filter(|parent| child_lane.zip(lanes.get(&parent.execution_id.0))
                    .is_some_and(|(child, outer)| outer.start <= child.start && child.start <= outer.end));
            let Some(parent) = parent else {
                reasons.insert("nested_parent_execution_ambiguous_or_outside_envelope"); continue;
            };
            // The cell cannot emit while its runtime is suspended. An
            // invocation admitted by core during that interval was already
            // emitted at the suspension, even if dispatch was queued.
            let fork_not_after = parent_joins.get(parent.execution_id.0.as_str()).zip(child_lane)
                .and_then(|(joins, child)| joins.iter().find(|join| child.start < join.resumed))
                .map(|join| join.suspended);
            dependencies.bind(&mut lanes, &mut reasons, &call.execution_id.0,
                &parent.execution_id.0, DependencyRelation::NestedEmittedBy, fork_not_after);
            for prior in predecessors.into_iter().flatten() {
                let prior = call.parent_cell_id.as_deref().zip(prior.as_str())
                    .and_then(|key| inputs.nested_calls.get(&key)).copied().flatten();
                let Some(prior) = prior else {
                    reasons.insert("nested_result_identity_not_retained"); continue;
                };
                dependencies.bind(&mut lanes, &mut reasons, &call.execution_id.0,
                    &prior.execution_id.0, DependencyRelation::NestedConsumesToolResult, None);
            }
        }
        for call in &timing.tool_calls {
            if !dependencies.emitted.contains(call.execution_id.0.as_str()) {
                reasons.insert(if call.source == TurnTimingToolCallSource::Direct {
                    "model_prefix_release_not_recorded"
                } else { "nested_fork_join_not_recorded" });
            }
        }
    } else { reasons.insert("causal_relations_not_recorded"); }

    if let Some(agents) = timing.measurement_evidence.as_ref().map(|evidence| &evidence["causalAgents"]) {
        if agents["complete"] != true { reasons.insert("agent_causal_capture_dropped"); }
        for link in agents["rows"].as_array().into_iter().flatten().filter(|row| row["kind"] == CausalAgentKind::Spawn.as_str()) {
            let point = link["executionId"].as_str().zip(link["atMs"].as_u64())
                .and_then(|(id, at)| lanes.get_mut(id).and_then(|lane|
                    at.checked_mul(1_000_000).and_then(|at| lane.release(id, at))));
            if point.is_none() { reasons.insert("agent_spawn_execution_or_endpoint_not_retained"); }
        }
    }
    parent_joins.retain(|id, joins| {
        let Some(lane) = lanes.get_mut(*id) else { return false; };
        joins.retain(|join| {
            if lane.releases.iter().any(|at| join.suspended < *at && *at < join.resumed) {
                reasons.insert("nested_parent_release_during_suspension");
                return false;
            }
            lane.cuts.extend([join.suspended, join.resumed]);
            lane.releases.insert(join.suspended);
            true
        });
        !joins.is_empty()
    });
    let mut retained = RetainedNodes::default();
    let lanes_fit = project_lanes(&mut retained, &mut lanes, &retry_attempts, &parent_joins,
        timeline.duration_ns).is_some();
    // Do not derive handoffs or connectivity from a graph missing causal inputs.
    if dependencies.exceeded || !lanes_fit || insert_handoffs(&mut retained, &mut reasons, &sampling_waits).is_none() {
        reasons.insert(RETENTION_EXCEEDED);
    } else {
        // Traversal may only draw conclusions from the untruncated graph.
        check_connectivity(&retained.nodes, &mut reasons);
    }
    let mut nodes = retained.nodes;

    // Whole-envelope repeat annotations cannot silently become first-fragment
    // attributions. Keep them in measurementEvidence; apply only unsplit lanes.
    if let Some(rows) = timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence["dependencyNodes"].as_array()) {
        let unsplit = |id: &str| !retry_attempts.contains_key(id)
            && lanes.get(id).is_some_and(|lane| lane.cuts.len() <= 2
                && (lane.kind == Kind::Model || covers(&lane.handler, lane.start, lane.end))
                && lane.waits.is_empty());
        for annotation in rows {
            let Some(id) = annotation["id"].as_str() else { continue; };
            let repeat = annotation["repeatOf"].as_str();
            // A whole-operation comparison needs both complete unsplit lanes.
            if !unsplit(id) || repeat.is_some_and(|prior| !unsplit(prior) || !nodes.contains_key(prior)) {
                continue;
            }
            if let Some(row) = nodes.get_mut(id) {
                row.repeat_of = repeat.map(str::to_owned);
                row.work_identity = annotation["workIdentity"].as_str().map(str::to_owned);
                row.input_identity = annotation["inputIdentity"].as_str().map(str::to_owned);
                row.necessity = annotation["necessity"].as_str().map(str::to_owned);
                // A label must not replace or impersonate native endpoint evidence.
                if row.evidence_ref.is_none() {
                    row.evidence_ref = annotation["evidenceRef"].as_str()
                        .filter(|reference| !reference.starts_with("requestOwnerClosures:")
                            && !reference.starts_with("toolOwnerClosures:"))
                        .map(str::to_owned);
                }
                row.necessity_evidence = annotation["necessityEvidence"].as_array().into_iter().flatten()
                    .filter_map(|reference| reference.as_str().map(str::to_owned)).collect();
            }
        }
    }
    Some(TurnTimingDependencyGraph {
        schema_version: 2, complete: reasons.is_empty(), includes_descendants: false,
        clock_domain_id: timeline.clock_domain_id.clone(), started_at_ns: timeline.started_at_ns,
        duration_ns: timeline.duration_ns, start_node: "start".into(), finish_node: "finish".into(),
        nodes: nodes.into_values().collect(),
        unavailable_reasons: reasons.into_iter().map(str::to_owned).collect(),
    })
}
