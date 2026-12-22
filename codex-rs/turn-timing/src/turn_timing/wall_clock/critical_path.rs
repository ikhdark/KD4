//! Critical-path reconstruction and metrics that depend on the binding prerequisites.

use std::collections::{BTreeSet, HashMap};

use codex_protocol::protocol::{TurnTiming, TurnTimingGenerationPurpose};
use codex_protocol::timing::TurnTimingDependencyGraph;
use codex_protocol::timing::TurnTimingDependencyNode as Node;
use codex_protocol::timing::TurnTimingDependencyNodeKind as Kind;
use serde_json::Value;
use serde_json::json;

use super::{MAX_REASONS, Operations, Span, length, merged, ratio, reasons, span, status, unavailable};
use super::MetricStatus;
use codex_protocol::timing::ModelAttemptOutcome;
use crate::turn_timing::ToolDispatchOutcome;

const MAX_PATH_ROWS: usize = 8;

pub(super) struct PathAnalysis<'a> {
    path: Vec<&'a Node>,
    /// Composition label of each path node, parallel to `path`.
    labels: Vec<&'static str>,
    elapsed: u64,
    model: u64,
    tool: u64,
    nested_cell: u64,
    wait: u64,
    handoff: u64,
    retry_handoff: u64,
    execution_span: u64,
    execution_work: u64,
    contiguous: bool,
}

impl PathAnalysis<'_> {
    fn execution(&self) -> u64 {
        self.model.saturating_add(self.tool)
    }
}

fn node_duration(node: &Node) -> Option<u64> {
    node.end_ns?.checked_sub(node.start_ns?)
}

/// A Code Mode cell that emitted nested calls overlaps their nodes; its
/// segments are orchestration envelopes, not additional execution work.
fn nested_cell(node: &Node, parents: &BTreeSet<&str>) -> bool {
    node.kind == Kind::Tool
        && parents.contains(node.id.split(":segment-").next().unwrap_or_default())
}

pub(super) fn analyze_graph<'a>(
    graph: Option<&'a TurnTimingDependencyGraph>,
    parents: &BTreeSet<&str>,
) -> Result<PathAnalysis<'a>, Value> {
    let Some(graph) = graph else {
        return Err(unavailable("dependency_graph_not_recorded"));
    };
    if !graph.complete {
        let graph_reasons = graph
            .unavailable_reasons
            .iter()
            .take(MAX_REASONS)
            .collect::<Vec<_>>();
        return Err(json!({"status": MetricStatus::Unavailable, "reason": "dependency_graph_incomplete",
            "graphReasons": graph_reasons}));
    }
    let index: HashMap<&str, &Node> = graph
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    if index.len() != graph.nodes.len() {
        return Err(unavailable("duplicate_graph_node_identity"));
    }
    let mut indegree: HashMap<&str, usize> = HashMap::with_capacity(index.len());
    let mut successors: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in &graph.nodes {
        if node_duration(node).is_none() {
            return Err(unavailable("graph_node_span_invalid"));
        }
        indegree.entry(node.id.as_str()).or_insert(0);
        for dependency in &node.depends_on {
            if !index.contains_key(dependency.as_str()) {
                return Err(unavailable("unknown_graph_dependency"));
            }
            successors
                .entry(dependency.as_str())
                .or_default()
                .push(node.id.as_str());
            *indegree.entry(node.id.as_str()).or_insert(0) += 1;
        }
    }
    let mut ready = indegree
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let mut order = Vec::with_capacity(index.len());
    while let Some(id) = ready.pop() {
        order.push(id);
        for next in successors.get(id).into_iter().flatten() {
            if let Some(count) = indegree.get_mut(next) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    ready.push(*next);
                }
            }
        }
    }
    if order.len() != index.len() {
        return Err(unavailable("cyclic_task_graph"));
    }
    let execution = |node: &Node| match node.kind {
        Kind::Tool if nested_cell(node, parents) => 0,
        Kind::Model | Kind::Tool => node_duration(node).unwrap_or(0),
        Kind::Boundary | Kind::Wait => 0,
    };
    let mut best: HashMap<&str, u64> = HashMap::with_capacity(order.len());
    let mut execution_work = 0u64;
    for id in &order {
        let node = index[id];
        let weight = execution(node);
        execution_work = execution_work.saturating_add(weight);
        let prior = node
            .depends_on
            .iter()
            .map(|dependency| best.get(dependency.as_str()).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        best.insert(*id, prior.saturating_add(weight));
    }
    let Some(finish) = index.get(graph.finish_node.as_str()).copied() else {
        return Err(unavailable("finish_node_not_recorded"));
    };
    // Walk back through each node's binding (latest-finishing) prerequisite.
    let mut path = vec![finish];
    let mut current = finish;
    while !current.depends_on.is_empty() && path.len() <= index.len() {
        let next = current
            .depends_on
            .iter()
            .filter_map(|id| index.get(id.as_str()).copied())
            .max_by(|a, b| {
                a.end_ns
                    .cmp(&b.end_ns)
                    .then(node_duration(a).cmp(&node_duration(b)))
                    .then(b.id.cmp(&a.id))
            });
        let Some(next) = next else {
            break;
        };
        path.push(next);
        current = next;
    }
    if current.id != graph.start_node {
        return Err(unavailable("critical_path_not_rooted_at_start"));
    }
    path.reverse();
    let mut analysis = PathAnalysis {
        path,
        labels: Vec::new(),
        elapsed: 0,
        model: 0,
        tool: 0,
        nested_cell: 0,
        wait: 0,
        handoff: 0,
        retry_handoff: 0,
        execution_span: best.get(finish.id.as_str()).copied().unwrap_or(0),
        execution_work,
        contiguous: true,
    };
    let mut previous_end = None;
    for node in &analysis.path {
        let duration = node_duration(node).unwrap_or(0);
        if previous_end.is_some_and(|end| Some(end) != node.start_ns) {
            analysis.contiguous = false;
        }
        previous_end = node.end_ns;
        analysis.elapsed = analysis.elapsed.saturating_add(duration);
        let (label, bucket) = match node.kind {
            Kind::Model => ("model", &mut analysis.model),
            Kind::Tool if nested_cell(node, parents) => ("nested_cell", &mut analysis.nested_cell),
            Kind::Tool => ("tool", &mut analysis.tool),
            Kind::Wait => ("wait", &mut analysis.wait),
            Kind::Boundary if node.id.contains(":retry-handoff-") => {
                ("retry_handoff", &mut analysis.retry_handoff)
            }
            Kind::Boundary => ("handoff", &mut analysis.handoff),
        };
        *bucket = bucket.saturating_add(duration);
        analysis.labels.push(label);
    }
    Ok(analysis)
}

pub(super) fn critical_path_duration(path: &Result<PathAnalysis<'_>, Value>) -> Value {
    let analysis = match path {
        Ok(analysis) => analysis,
        Err(reason) => return reason.clone(),
    };
    let mut longest = analysis
        .path
        .iter()
        .zip(&analysis.labels)
        .filter_map(|(node, label)| Some((node_duration(node)?, *node, *label)))
        .filter(|(duration, _, _)| *duration > 0)
        .collect::<Vec<_>>();
    longest.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    let longest = longest
        .into_iter()
        .take(MAX_PATH_ROWS)
        .map(|(duration, node, label)| json!({"id": node.id, "kind": label, "durationNs": duration}))
        .collect::<Vec<_>>();
    json!({
        "status": MetricStatus::Available,
        "valueNs": analysis.elapsed,
        "executionNs": analysis.execution(),
        "composition": {
            "modelNs": analysis.model,
            "toolNs": analysis.tool,
            "nestedCellNs": analysis.nested_cell,
            "waitNs": analysis.wait,
            "handoffNs": analysis.handoff,
            "retryHandoffNs": analysis.retry_handoff,
        },
        "compositionBasis": "physical_model_transport_and_tool_handler_segments; wait_includes_instrumented_await_envelopes",
        "pathNodeCount": analysis.path.len(),
        "contiguous": analysis.contiguous,
        "longestPathNodes": longest,
    })
}

pub(super) fn critical_share(path: &Result<PathAnalysis<'_>, Value>, duration: u64) -> (Value, Value, Value) {
    let analysis = match path {
        Ok(analysis) => analysis,
        Err(reason) => return (reason.clone(), reason.clone(), reason.clone()),
    };
    let utilization = json!({"status": MetricStatus::Available,
        "ratio": ratio(analysis.execution(), analysis.elapsed),
        "numeratorNs": analysis.execution(), "denominatorNs": analysis.elapsed});
    let work_span = json!({"status": MetricStatus::Available,
        "ratio": ratio(analysis.execution_work, analysis.execution_span),
        "workNs": analysis.execution_work, "spanNs": analysis.execution_span});
    let amplification = json!({"status": MetricStatus::Available,
        "factor": ratio(duration, analysis.execution()),
        "turnDurationNs": duration, "baselineNs": analysis.execution(),
        "baseline": "execution_time_on_elapsed_critical_path",
        "crossRunBaseline": {"status": MetricStatus::RequiresMatchedComparison}});
    (utilization, work_span, amplification)
}

pub(super) fn regression_components(timing: &TurnTiming, path: &Result<PathAnalysis<'_>, Value>) -> Value {
    let exclusive = &timing.exclusive;
    let parts = [
        ("modelOnlyNs", exclusive.model_only_ns),
        ("toolOnlyNs", exclusive.tool_only_ns),
        ("modelPlusToolNs", exclusive.model_plus_tool_ns),
        ("interactiveOnlyWaitNs", exclusive.interactive_only_wait_ns),
        ("interactivePlusMachineNs", exclusive.interactive_plus_machine_ns),
        ("retryOnlyNs", exclusive.retry_only_ns),
        ("orchestrationNs", exclusive.orchestration_ns),
        ("standaloneWorkNs", exclusive.standalone_work_ns),
        ("finalizationNs", exclusive.finalization_ns),
        ("unclassifiedNs", exclusive.unclassified_ns),
    ];
    let sum = parts.iter().fold(0u64, |sum, (_, value)| sum.saturating_add(*value));
    let critical = path.as_ref().ok().map(|analysis| json!({
        "modelNs": analysis.model, "toolNs": analysis.tool, "nestedCellNs": analysis.nested_cell,
        "waitNs": analysis.wait, "handoffNs": analysis.handoff, "retryHandoffNs": analysis.retry_handoff,
    }));
    json!({
        "status": MetricStatus::RequiresMatchedComparison,
        "components": {
            "exclusive": parts.iter().map(|(name, value)| (name.to_string(), json!(value))).collect::<serde_json::Map<_, _>>(),
            "exclusiveSumNs": sum,
            "additive": timing.profile_valid && sum == timing.inclusive_duration_ns,
            "criticalPath": critical,
        },
    })
}

pub(super) fn recovery_amplification(ops: &Operations<'_>, timing: &TurnTiming, path: &Result<PathAnalysis<'_>, Value>, duration: u64) -> Value {
    let seconds = |value: &Value| value.as_f64().filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| (value * 1e9).round() as u64);
    let mut gaps = ops.gaps.clone();
    let mut failures = Vec::new();
    let mut recovery = Vec::new();
    let mut requests = BTreeSet::new();
    let telemetry = timing.recovery_telemetry.as_ref();
    match telemetry {
        Some(telemetry) => {
            if telemetry["scope_complete"] != true || telemetry["events_complete"] != true {
                gaps.insert("recovery_telemetry_incomplete");
            }
            for attempt in telemetry["attempts"].as_array().into_iter().flatten() {
                // An owner-exit span can close local work without establishing
                // whether the transport failed. Do not report complete recovery
                // coverage just because every dispatch was retained.
                let outcome = attempt["outcome"].as_str().and_then(ModelAttemptOutcome::from_wire);
                if outcome.is_none() {
                    gaps.insert("model_attempt_outcome_missing");
                }
                // A cancelled attempt (for example a user interrupt) is not a
                // failure; a retry it triggered is still recovery-induced.
                let failed = outcome == Some(ModelAttemptOutcome::Failed);
                if !failed && attempt["recovery_induced"] != true {
                    continue;
                }
                if let Some(id) = attempt["request_id"].as_str() {
                    requests.insert(id.to_owned());
                }
                if let Some(attempt_span) = span(seconds(&attempt["start_time"]), seconds(&attempt["end_time"])) {
                    if failed {
                        failures.push(attempt_span);
                    } else {
                        recovery.push(attempt_span);
                    }
                } else {
                    gaps.insert("recovery_attempt_endpoint_missing_or_invalid");
                }
            }
            for event in telemetry["events"].as_array().into_iter().flatten() {
                if let Some(event_span) = span(seconds(&event["start_time"]), seconds(&event["end_time"])) {
                    recovery.push(event_span);
                } else {
                    gaps.insert("recovery_event_endpoint_missing_or_invalid");
                }
            }
        }
        None => {
            gaps.insert("recovery_telemetry_not_recorded");
        }
    }
    let mut owners = BTreeSet::new();
    for operation in &ops.tools {
        if matches!(
            operation.call.outcome.as_deref().and_then(ToolDispatchOutcome::from_wire),
            Some(ToolDispatchOutcome::Failed | ToolDispatchOutcome::Failure | ToolDispatchOutcome::Error)
        ) {
            owners.insert(operation.call.execution_id.0.clone());
            failures.extend(operation.envelope);
        }
    }
    for (request, envelope) in &ops.models {
        if matches!(request.generation_purpose,
            Some(TurnTimingGenerationPurpose::FailureDiagnosis | TurnTimingGenerationPurpose::Repair))
        {
            owners.insert(crate::turn_timing::generation_id(request.generation_index));
            recovery.push(*envelope);
        }
    }
    let clip = |spans: Vec<Span>| merged(spans.into_iter().map(|(start, end)| (start.min(duration), end.min(duration))).collect());
    let failures = clip(failures);
    let affected = clip(failures.iter().copied().chain(recovery).collect());
    // Owner lanes ("tool-execution-N", "generation-N") contain no ':', so a
    // node belongs to an owner exactly when its id's first segment matches.
    let critical = path.as_ref().ok().map(|analysis| {
        analysis.path.iter().filter(|node| {
            node.id.contains(":retry-handoff-")
                || node.sampling_request_id.as_ref().is_some_and(|id| requests.contains(id))
                || owners.contains(node.id.split(':').next().unwrap_or_default())
        }).filter_map(|node| node_duration(node)).fold(0u64, u64::saturating_add)
    });
    json!({
        "status": status(&gaps),
        "valueNs": length(&affected),
        "failureNs": length(&failures),
        "amplificationFactor": ratio(length(&affected), length(&failures)),
        "criticalPathNs": critical,
        "gaps": reasons(&gaps),
    })
}
