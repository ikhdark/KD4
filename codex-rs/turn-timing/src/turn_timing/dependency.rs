//! Segmented owner-recorded dependencies. A streamed prefix releases a tool,
//! not the rest of its model request. This projection never changes scheduling.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use codex_protocol::protocol::{
    ToolLifecycleBoundary, TurnTiming, TurnTimingModelRequest, TurnTimingToolCall,
    TurnTimingToolCallSource,
};
use serde_json::Value;
use codex_protocol::timing::{
    TurnTimingDependencyGraph, TurnTimingDependencyNode as Node,
    TurnTimingDependencyNodeKind as Kind,
};

const MAX_NODES: usize = 8192;
const MAX_EDGES: usize = 32768;
const RETENTION_EXCEEDED: &str = "dependency_graph_retention_exceeded";

#[derive(Default)]
struct RetainedNodes {
    nodes: BTreeMap<String, Node>,
    edge_count: usize,
}

impl RetainedNodes {
    fn replaced_edges(&self, id: &str) -> usize {
        self.nodes.get(id).map_or(0, |node| node.depends_on.len())
    }

    fn fits(&self, id: &str, edges: usize) -> bool {
        (self.nodes.len() < MAX_NODES || self.nodes.contains_key(id))
            && edges <= MAX_EDGES - (self.edge_count - self.replaced_edges(id))
    }

    fn insert(&mut self, row: Node) -> Option<()> {
        let edges = row.depends_on.len();
        if !self.fits(&row.id, edges) { return None; }
        self.edge_count = self.edge_count - self.replaced_edges(&row.id) + edges;
        self.nodes.insert(row.id.clone(), row);
        Some(())
    }
}

fn node(id: String, kind: Kind, start: u64, end: u64, deps: Vec<String>) -> Node {
    Node {
        id, kind, start_ns: Some(start), end_ns: Some(end), depends_on: deps,
        sampling_request_id: None, repeat_of: None, work_identity: None,
        input_identity: None, necessity: None, necessity_evidence: Vec::new(),
        evidence_ref: None,
    }
}

const NS_PER_MS: u64 = 1_000_000;

fn ns(ms: Option<u64>) -> Option<u64> {
    ms.and_then(|ms| ms.checked_mul(NS_PER_MS))
}

pub(super) type Span = (u64, u64);

type Unique<'a, K, V> = HashMap<K, Option<&'a V>>;

fn index_unique<'a, K: Eq + std::hash::Hash, V>(
    index: &mut Unique<'a, K, V>, key: K, row: &'a V,
) {
    index.entry(key).and_modify(|match_| *match_ = None).or_insert(Some(row));
}

pub(super) struct Inputs<'a> {
    nested: Unique<'a, (&'a str, &'a str), Value>,
    parent_joins: Unique<'a, (&'a str, &'a str), Value>,
    executions: Unique<'a, &'a str, TurnTimingToolCall>,
    nested_calls: Unique<'a, (&'a str, &'a str), TurnTimingToolCall>,
    legacy_parents: Unique<'a, &'a str, TurnTimingToolCall>,
    requests: Unique<'a, &'a str, Value>,
    tools: Unique<'a, &'a str, Value>,
    attempts: Unique<'a, &'a str, Value>,
    duplicate_attempt_ids: HashSet<&'a str>,
}

fn nested_key(call: &TurnTimingToolCall) -> Option<(&str, &str)> {
    Some((call.parent_cell_id.as_deref()?, call.runtime_tool_call_id.as_deref()?))
}

fn closure_rows<'a>(timing: &'a TurnTiming, name: &str) -> Option<&'a [Value]> {
    let packet = timing.measurement_evidence.as_ref()?.get(name)?;
    let rows = packet["rows"].as_array()?;
    (packet["complete"] == true && packet["schemaVersion"] == 1
        && packet["actualCount"].as_u64()? == rows.len() as u64).then_some(rows)
}

impl<'a> Inputs<'a> {
    pub(super) fn new(timing: &'a TurnTiming) -> Self {
        let mut indexing = Self {
            nested: HashMap::new(), parent_joins: HashMap::new(), executions: HashMap::new(),
            nested_calls: HashMap::new(), legacy_parents: HashMap::new(),
            requests: HashMap::new(), tools: HashMap::new(), attempts: HashMap::new(),
            duplicate_attempt_ids: HashSet::new(),
        };
        let mut seen_attempts = HashSet::new();
        for attempt in timing.model_requests.iter().flat_map(|request| &request.physical_attempt_ids) {
            if !seen_attempts.insert(attempt.as_str()) {
                indexing.duplicate_attempt_ids.insert(attempt.as_str());
            }
        }
        if let Some(rows) = timing.measurement_evidence.as_ref()
            .and_then(|evidence| evidence["nestedDependencies"]["rows"].as_array())
        {
            for row in rows {
                if let Some(key) = row["cellId"].as_str().zip(row["runtimeCallId"].as_str()) {
                    index_unique(&mut indexing.nested, key, row);
                }
            }
        }
        for row in closure_rows(timing, "nestedParentJoins").into_iter().flatten() {
            if let Some(key) = row["cellId"].as_str().zip(row["runtimeCallId"].as_str()) {
                index_unique(&mut indexing.parent_joins, key, row);
            }
        }
        for tool in &timing.tool_calls {
            index_unique(&mut indexing.executions, tool.execution_id.0.as_str(), tool);
            match tool.source {
                TurnTimingToolCallSource::Direct => {
                    index_unique(&mut indexing.legacy_parents, tool.call_id.as_str(), tool);
                }
                TurnTimingToolCallSource::CodeMode => {
                    if let Some(key) = nested_key(tool) {
                        index_unique(&mut indexing.nested_calls, key, tool);
                    }
                }
            }
        }
        for row in closure_rows(timing, "requestOwnerClosures").into_iter().flatten() {
            if let Some(id) = row["samplingRequestId"].as_str() {
                index_unique(&mut indexing.requests, id, row);
            }
        }
        for row in closure_rows(timing, "toolOwnerClosures").into_iter().flatten() {
            if let Some(id) = row["executionId"].as_str() {
                index_unique(&mut indexing.tools, id, row);
            }
        }
        if let Some(rows) = timing.recovery_telemetry.as_ref()
            .and_then(|telemetry| telemetry["attempts"].as_array())
        {
            for row in rows {
                if let Some(attempt) = row["attempt_id"].as_str() {
                    index_unique(&mut indexing.attempts, attempt, row);
                }
            }
        }
        indexing
    }

    pub(super) fn tool(&self, id: &str) -> Option<&'a TurnTimingToolCall> {
        self.executions.get(id).copied().flatten()
    }

    fn nested_row(&self, call: &TurnTimingToolCall) -> Option<&'a Value> {
        let key = nested_key(call)?;
        if !self.nested_calls.get(&key).copied().flatten().is_some_and(|retained| std::ptr::eq(retained, call)) {
            return None;
        }
        self.nested.get(&key).copied().flatten()
    }

    pub(super) fn nested_parent(
        &self, call: &TurnTimingToolCall, allow_legacy: bool,
    ) -> Option<&'a TurnTimingToolCall> {
        let key = nested_key(call);
        let call_id = call.parent_call_id.as_deref()?;
        if key.is_some_and(|key| self.nested_calls.get(&key).is_some_and(Option::is_none)) {
            return None;
        }
        // A duplicate row or a supplied native execution that fails to match
        // must not silently fall back to a provider-visible ID.
        let row = key.and_then(|key| self.nested.get(&key));
        let parent = match row {
            Some(Some(row)) if !row["parentExecutionId"].is_null() => {
                self.tool(row["parentExecutionId"].as_str()?)?
            }
            Some(None) => return None,
            _ if allow_legacy => {
                let candidate = self.legacy_parents.get(call_id).copied().flatten()?;
                self.tool(candidate.execution_id.0.as_str())
                    .filter(|parent| std::ptr::eq(*parent, candidate))?
            }
            _ => return None,
        };
        (parent.source == TurnTimingToolCallSource::Direct && parent.call_id == call_id)
            .then_some(parent)
    }

    pub(super) fn delivered_release(&self, call: &TurnTimingToolCall) -> Option<u64> {
        if call.source == TurnTimingToolCallSource::Direct {
            return call.delivered_at_ms;
        }
        self.nested_row(call)?.get("releasedAtMs")?.as_u64()
    }

    fn exact_relay_delivery(&self, timing: &TurnTiming, call: &TurnTimingToolCall) -> Option<u64> {
        let id = call.execution_id.0.as_str();
        if call.source != TurnTimingToolCallSource::Direct || call.delivered_at_ms.is_none()
            || !self.tool(id).is_some_and(|retained| std::ptr::eq(retained, call))
        {
            return None;
        }
        let inventory = timing.measurement_evidence.as_ref()?.get("toolRelayDeliveries")?;
        if inventory["basis"] != "relay_delivery_turn_monotonic_ns" {
            return None;
        }
        inventory["byExecutionId"].get(id)?.as_u64()
    }

    // A stopped local sampling owner supplies a typed cessation, not provider
    // completion. Bind to both the sampling identity and its physical inventory.
    pub(super) fn request_end(&self, request: &TurnTimingModelRequest) -> Option<u64> {
        if request.completed_ms.is_some() { return request.completed_ms; }
        let row = self.requests.get(request.sampling_request_id.as_deref()?).copied().flatten()?;
        if row["basis"] != "sampling_future_scope_exit" || row["providerCompleted"] != false
            || row["dispatchMs"].as_u64() != request.dispatch_ms
            || !row["physicalAttemptIds"].as_array().is_some_and(|ids| ids.iter()
                .map(Value::as_str)
                .eq(request.physical_attempt_ids.iter().map(|id| Some(id.as_str()))))
        { return None; }
        row["ownerEndMs"].as_u64()
    }

    // A cancelled/interrupted dispatch owner can close its own work envelope;
    // a cessation is never a result release or evidence of success.
    pub(super) fn tool_owner_end(&self, call: &TurnTimingToolCall) -> Option<u64> {
        let outcome = call.outcome.as_deref()?;
        let typed_owner_cut = match call.source {
            TurnTimingToolCallSource::Direct => matches!(outcome, "cancelled" | "interrupted"),
            TurnTimingToolCallSource::CodeMode => outcome == "interrupted",
        };
        if !typed_owner_cut
            || call.delivered_at_ms.is_some() || call.output_model_visible_at_ms.is_some()
        { return None; }
        let row = self.tools.get(call.execution_id.0.as_str()).copied().flatten()?;
        if row["basis"] != "tool_dispatch_owner_exit" || row["deliveredAtOwnerExit"] != false
            || row["acceptedMs"].as_u64() != call.accepted_at_ms
            || row["outcome"].as_str() != Some(outcome)
        { return None; }
        row["ownerEndMs"].as_u64()
    }

    /// Model execution excludes transport retry gaps. Single older rows with
    /// no matching transport evidence retain their historical endpoint basis.
    pub(super) fn model_attempts(&self, request: &'a TurnTimingModelRequest) -> Option<Vec<Attempt<'a>>> {
        let id = request.sampling_request_id.as_deref().unwrap_or_default();
        let dispatch = ns(request.dispatch_ms)?;
        let request_end = ns(self.request_end(request));
        let legacy = || Some(vec![Attempt {
            start: dispatch, end: request_end?, request: id,
            owner_end: request.completed_ms.is_none(),
        }]);
        let ids = &request.physical_attempt_ids;
        if ids.iter().any(|attempt| attempt.is_empty() || self.duplicate_attempt_ids.contains(attempt.as_str())) {
            return None;
        }
        if ids.is_empty() || (ids.len() == 1 && !self.attempts.contains_key(ids[0].as_str())) {
            return legacy();
        }
        let mut physical: Vec<Attempt<'_>> = Vec::with_capacity(ids.len());
        for (index, physical_id) in ids.iter().enumerate() {
            let row = self.attempts.get(physical_id.as_str()).copied().flatten()?;
            if id.is_empty() || row["request_id"].as_str() != Some(id) {
                return None;
            }
            let start = attempt_endpoint(&row["start_time"])?;
            let (end, owner_end) = match attempt_endpoint(&row["end_time"]) {
                Some(end) if row["retention_status"] == "complete"
                    && matches!(row["outcome"].as_str(), Some("success" | "failed" | "cancelled")) => (end, false),
                None if row["end_time"].is_null() && row["retention_status"] == "incomplete"
                    && index + 1 == ids.len() && request.completed_ms.is_none() =>
                    (request_end?, true),
                _ => return None,
            };
            if (index == 0 && start != dispatch) || start > end
                || physical.last().is_some_and(|prior| prior.end > start)
            { return None; }
            physical.push(Attempt { start, end, request: id, owner_end });
        }
        Some(physical)
    }
}

fn attempt_endpoint(value: &Value) -> Option<u64> {
    // MeasurementCapture serializes integer nanoseconds as seconds. Recover
    // that precision before truncating, as public_ms does for the same clock
    // sample. Rounding to milliseconds can put an attempt past its owner.
    let seconds = value.as_f64().filter(|seconds| *seconds >= 0.0)?;
    let nanos = (seconds * 1e9).round();
    if nanos >= u64::MAX as f64 {
        return None;
    }
    Some(nanos as u64 / NS_PER_MS * NS_PER_MS)
}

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

pub(super) struct Attempt<'a> {
    pub(super) start: u64,
    pub(super) end: u64,
    request: &'a str,
    owner_end: bool,
}

// Build per-attempt dispatch markers and exact work spans within a retried
// generation. A retry gap is a causal handoff, not model work. Timestamp
// rounding can put a whole attempt at one cut (including the final cut).
fn retry_segments(
    nodes: &mut RetainedNodes, id: &str, lane: &Lane,
    attempts: &[Attempt<'_>], mut previous: String,
) -> Option<String> {
    let mut cuts = lane.cuts.iter().copied().peekable();
    let mut dispatches = attempts.iter().enumerate().peekable();
    let mut current = &attempts[0];
    let mut active_request = lane.request.as_deref();
    let mut segments = 0;
    let mut push_work = |nodes: &mut RetainedNodes, previous: String,
                         start, end, attempt: &Attempt<'_>| {
        let key = if segments == 0 { id.to_owned() } else { format!("{id}:segment-{segments}") };
        segments += 1;
        let mut work = node(key.clone(), Kind::Model, start, end, vec![previous]);
        work.sampling_request_id = Some(attempt.request.to_owned());
        if attempt.owner_end {
            work.evidence_ref = Some(format!("requestOwnerClosures:{}", attempt.request));
        }
        nodes.insert(work)?;
        Some(key)
    };
    while let Some(at) = cuts.next() {
        while let Some((index, attempt)) = dispatches.next_if(|(_, attempt)| attempt.start == at) {
            current = attempt;
            if index != 0 {
                let key = format!("{id}:attempt-{index}:dispatch");
                let mut dispatch = node(key.clone(), Kind::Boundary, at, at, vec![previous]);
                if active_request != Some(attempt.request) {
                    dispatch.sampling_request_id = Some(attempt.request.to_owned());
                    active_request = Some(attempt.request);
                }
                nodes.insert(dispatch)?;
                previous = key;
            }
            if current.start == current.end {
                previous = push_work(nodes, previous, at, at, current)?;
            }
        }
        if let Some(&end) = cuts.peek() {
            let anchor = format!("{id}:at-{end}");
            if at < current.end {
                previous = push_work(nodes, previous, at, end, current)?;
            } else {
                // Keep :at-{end} an instantaneous release; gap time belongs to
                // a separate boundary span rather than the release itself.
                let gap_kind = if dispatches.peek().is_some() { "retry-handoff" } else { "model-handoff" };
                let gap = format!("{id}:{gap_kind}-{at}");
                nodes.insert(node(gap.clone(), Kind::Boundary, at, end, vec![previous]))?;
                previous = gap;
            }
            nodes.insert(node(anchor.clone(), Kind::Boundary, end, end, vec![previous]))?;
            previous = anchor;
        }
    }
    Some(previous)
}

impl Lane {
    fn release(&mut self, id: &str, at: u64) -> Option<String> {
        if !(self.start..=self.end).contains(&at) { return None; }
        self.cuts.insert(at);
        self.releases.insert(at);
        Some(format!("{id}:at-{at}"))
    }
}

/// Pair observed HandlerStart/HandlerReturn events. A legacy row without
/// event history retains the scalar handler interval; a reentered row without
/// matching pairs cannot stand for a continuous handler envelope.
pub(super) fn handler_lifecycle_is_partial(timing: &TurnTiming, call: &TurnTimingToolCall) -> bool {
    timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence["toolHandlerLifecycleOmissions"]["byExecutionId"]
            .get(call.execution_id.0.as_str()))
        .and_then(Value::as_u64)
        .is_some_and(|count| count != 0)
}

pub(super) fn handler_spans(call: &TurnTimingToolCall) -> Option<Vec<Span>> {
    let mut work = Vec::new();
    let mut open = None;
    for event in &call.lifecycle_events {
        match event.boundary {
            ToolLifecycleBoundary::HandlerStart if open.is_none() => {
                open = ns(Some(event.at_ms));
            }
            ToolLifecycleBoundary::HandlerReturn => {
                let start = open.take()?;
                let end = ns(Some(event.at_ms))?;
                if start > end || work.last().is_some_and(|&(_, prior)| prior > start) {
                    return None;
                }
                work.push((start, end));
            }
            ToolLifecycleBoundary::HandlerStart => return None,
            _ => {}
        }
    }
    if open.is_some() { return None; }
    if !work.is_empty() {
        return Some(work);
    }
    match (call.handler_entry_at_ms, call.handler_exit_at_ms) {
        (None, None) => Some(work),
        (Some(start), Some(end)) if start <= end && call.reentry_count == 0 =>
            Some(vec![(ns(Some(start))?, ns(Some(end))?)]),
        _ => None,
    }
}

fn merge_spans(mut spans: Vec<Span>) -> Vec<Span> {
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
        dependent: &'a str, prerequisite: &str, relation: &str,
        fork_not_after: Option<u64>,
    ) {
        let release = match relation {
            "emitted_by" | "nested_emitted_by" => {
                let at = lanes.get(dependent).map(|lane| lane.start.min(fork_not_after.unwrap_or(u64::MAX)));
                let point = at.and_then(|at| lanes.get_mut(prerequisite)
                    .and_then(|lane| lane.release(prerequisite, at)));
                if point.is_none() { reasons.insert("missing_prefix_release_endpoint"); }
                self.emitted.insert(dependent);
                point
            }
            "consumes_tool_result" | "nested_consumes_tool_result" => {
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
            "continues_generation" => {
                lanes.get(prerequisite).map(|_| format!("{prerequisite}:end"))
            }
            _ => return,
        };
        if let (Some(release), Some(lane)) = (release, lanes.get_mut(dependent)) {
            self.retain_unique(&mut lane.prerequisites, release);
        } else { reasons.insert("unbound_dependency_identity"); }
    }
}

fn project_lanes(
    retained: &mut RetainedNodes, lanes: &mut BTreeMap<String, Lane>,
    retry_attempts: &BTreeMap<String, Vec<Attempt<'_>>>,
    parent_joins: &BTreeMap<&str, Vec<ParentJoin<'_>>>, duration: u64,
) -> Option<()> {
    // Keep both endpoints even when only a prefix of the lanes can be retained.
    retained.insert(node("start".into(), Kind::Boundary, 0, 0, Vec::new()))?;
    let ends = lanes.keys().map(|id| format!("{id}:end")).collect::<Vec<_>>();
    retained.insert(node("finish".into(), Kind::Boundary, duration, duration,
        if ends.is_empty() { vec!["start".into()] } else { ends }))?;
    for (id, lane) in lanes {
        let mut previous = format!("{id}:at-{}", lane.start);
        let mut dispatch = node(previous.clone(), Kind::Boundary,
            lane.start, lane.start, std::mem::take(&mut lane.prerequisites).into_iter().collect());
        dispatch.sampling_request_id = lane.request.clone();
        retained.insert(dispatch)?;
        if let Some(attempts) = retry_attempts.get(id) {
            previous = retry_segments(retained, id, lane, attempts, previous)?;
        } else {
            // Even a zero-duration request has one identified model segment.
            let zero_length = (lane.cuts.len() == 1).then_some(lane.start);
            let ends = zero_length.into_iter().chain(lane.cuts.iter().copied().skip(1));
            let mut start = lane.start;
            let joins = parent_joins.get(id.as_str()).map(Vec::as_slice).unwrap_or_default();
            let mut pending = joins.iter().peekable();
            for (index, end) in ends.enumerate() {
                while let Some(join) = pending.next_if(|join| join.suspended == start) {
                    // The paused wrapper has no work edge through this
                    // span. Resume from the child and the pre-wait lane.
                    let boundary = format!("{id}:at-{}", join.resumed);
                    let mut resume = node(boundary.clone(), Kind::Boundary,
                        join.resumed, join.resumed, vec![format!("{}:end", join.child), previous]);
                    resume.evidence_ref = Some(format!("nestedParentJoins:{}", join.child));
                    retained.insert(resume)?;
                    previous = boundary;
                    start = join.resumed;
                }
                if !joins.is_empty() && end <= start {
                    continue;
                }
                let segment = if index == 0 { id.clone() } else { format!("{id}:segment-{index}") };
                let kind = if lane.kind == Kind::Model {
                    Kind::Model
                } else if covers(&lane.waits, start, end) {
                    Kind::Wait
                } else if covers(&lane.handler, start, end) {
                    Kind::Tool
                } else {
                    Kind::Boundary
                };
                let mut work = node(segment.clone(), kind, start, end, vec![previous.clone()]);
                work.sampling_request_id = lane.request.clone();
                if lane.kind == Kind::Model && lane.owner_end {
                    work.evidence_ref = lane.request.as_ref().map(|id| format!("requestOwnerClosures:{id}"));
                }
                if lane.kind == Kind::Tool && lane.owner_end {
                    work.evidence_ref = Some(format!("toolOwnerClosures:{id}"));
                }
                retained.insert(work)?;
                if end != start && (lane.kind == Kind::Model || lane.releases.contains(&end)) {
                    let boundary = format!("{id}:at-{end}");
                    retained.insert(node(boundary.clone(), Kind::Boundary,
                        end, end, vec![segment]))?;
                    previous = boundary;
                } else {
                    // Internal tool composition cuts have no external edge.
                    // Do not spend another graph node on a redundant anchor.
                    previous = segment;
                }
                start = end;
            }
        }
        let end = format!("{id}:end");
        retained.insert(node(end, Kind::Boundary, lane.end, lane.end, vec![previous]))?;
    }
    Some(())
}

fn insert_handoffs(
    retained: &mut RetainedNodes, reasons: &mut BTreeSet<&'static str>, sampling_waits: &[Span],
) -> Option<()> {
    // Handoffs cover a measured elapsed gap after explicit prerequisites.
    // Only a recorded sampling await or runtime-proven parent join is wait.
    // Snapshot only original nodes; handoffs inserted below are not inputs.
    let original_ids = retained.nodes.keys().filter(|id| id.as_str() != "start")
        .cloned().collect::<Vec<_>>();
    for id in original_ids {
        let row = &retained.nodes[&id];
        if row.depends_on.is_empty() { reasons.insert("unbound_task_span"); continue; }
        let previous = row.depends_on.iter().try_fold(0, |latest, dep| {
            Some(retained.nodes.get(dep)?.end_ns?.max(latest))
        });
        let Some(previous) = previous else {
            reasons.insert("missing_prerequisite_endpoint"); continue;
        };
        let start = row.start_ns.unwrap_or(0);
        let nested_join = row.evidence_ref.as_deref()
            .is_some_and(|reference| reference.starts_with("nestedParentJoins:"));
        if previous > start { reasons.insert("dependency_precedes_prerequisite_completion"); }
        if previous < start {
            let handoff = format!("{id}:handoff");
            if !retained.fits(&handoff, 1) { return None; }
            let mut incoming = std::mem::replace(
                &mut retained.nodes.get_mut(&id)?.depends_on, vec![handoff.clone()],
            );
            retained.edge_count = retained.edge_count - incoming.len() + 1;
            let mut through = previous;
            // Sampling awaits belong only to a sampling transition, not a
            // concurrent tool or to the turn-wide finishing boundary.
            if id.starts_with("generation-") {
                let first = sampling_waits.partition_point(|span| span.1 <= previous);
                for &(a, b) in &sampling_waits[first..] {
                    let wait_start = a.max(previous);
                    let wait_end = b.min(start);
                    if wait_start >= start { break; }
                    for (end, kind) in [(wait_start, Kind::Boundary), (wait_end, Kind::Wait)] {
                        if through >= end { continue; }
                        let key = format!("{handoff}-{through}");
                        retained.insert(node(key.clone(), kind, through, end, incoming))?;
                        through = end;
                        incoming = vec![key];
                    }
                }
            }
            let kind = if nested_join { Kind::Wait } else { Kind::Boundary };
            retained.insert(node(handoff, kind, through, start, incoming))?;
        }
    }
    Some(())
}

fn check_connectivity(nodes: &BTreeMap<String, Node>, reasons: &mut BTreeSet<&'static str>) {
    let mut pending = nodes.iter().map(|(id, row)| (id.clone(), row.depends_on.len()))
        .collect::<BTreeMap<_, _>>();
    let mut successors: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in nodes.values() { for dep in &row.depends_on {
        successors.entry(dep.clone()).or_default().push(row.id.clone());
    }}
    let mut ready = VecDeque::from(["start".to_owned()]);
    let mut visited = 0;
    while let Some(id) = ready.pop_front() {
        visited += 1;
        for child in successors.get(&id).into_iter().flatten() {
            if let Some(count) = pending.get_mut(child) {
                *count = count.saturating_sub(1);
                if *count == 0 { ready.push_back(child.clone()); }
            }
        }
    }
    if visited != nodes.len() { reasons.insert("cyclic_or_disconnected_task_graph"); }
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
    if timing.model_request_history_truncated != Some(false)
        || !generations.keys().copied().eq(0..timing.counters.logical_generation_count)
        || timing.model_requests.windows(2).any(|pair| pair[1].generation_index < pair[0].generation_index)
        || timing.counters.saturation_count != 0
    {
        reasons.insert("incomplete_request_inventory");
    }
    if !timing.tool_closure.has_complete_coverage()
        || timing.tool_call_timing_overflow != 0
        || timing.tool_calls.len() != timing.tool_closure.accepted_count as usize
    {
        reasons.insert("incomplete_tool_inventory");
    }
    let mut lanes = BTreeMap::new();
    let mut retry_attempts = BTreeMap::<String, Vec<Attempt<'_>>>::new();
    for (index, (generation, attempts)) in generations.iter().enumerate() {
        let id = format!("generation-{generation}");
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
        let Some(parent) = inputs.nested_parent(child, false) else { continue; };
        let Some((outer, inner)) = lanes.get(&parent.execution_id.0).zip(lanes.get(&child.execution_id.0)) else {
            continue;
        };
        let (Some(suspended), Some(resumed)) =
            (row["suspendedAtNs"].as_u64(), row["resumedAtNs"].as_u64())
        else { continue; };
        if !matches!(row["basis"].as_str(),
                Some("runtime_resumed_by_nested_result" | "runtime_top_level_promise_settled"))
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
        if !disjoint { reasons.insert("ambiguous_nested_parent_join"); }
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
            dependencies.bind(&mut lanes, &mut reasons, &edge.dependent, &edge.prerequisite, &edge.relation, None);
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
            let parent = inputs.nested_parent(call, false)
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
                &parent.execution_id.0, "nested_emitted_by", fork_not_after);
            if !joined_children.contains(call.execution_id.0.as_str()) {
                reasons.insert("nested_parent_join_not_recorded");
            }
            for prior in predecessors.into_iter().flatten() {
                let prior = call.parent_cell_id.as_deref().zip(prior.as_str())
                    .and_then(|key| inputs.nested_calls.get(&key)).copied().flatten();
                let Some(prior) = prior else {
                    reasons.insert("nested_result_identity_not_retained"); continue;
                };
                dependencies.bind(&mut lanes, &mut reasons, &call.execution_id.0,
                    &prior.execution_id.0, "nested_consumes_tool_result", None);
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
        for link in agents["rows"].as_array().into_iter().flatten().filter(|row| row["kind"] == "spawn") {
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
