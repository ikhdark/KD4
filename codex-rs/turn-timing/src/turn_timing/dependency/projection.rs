//! Materialize bounded graph nodes, retry segments and handoffs from dependency lanes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use codex_protocol::timing::TurnTimingDependencyNode as Node;

use super::{Attempt, Kind, Lane, MAX_EDGES, MAX_NODES, ParentJoin, Span, covers};

#[derive(Default)]
pub(super) struct RetainedNodes {
    pub(super) nodes: BTreeMap<String, Node>,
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

pub(super) fn project_lanes(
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

pub(super) fn insert_handoffs(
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
            if id.starts_with(crate::turn_timing::GENERATION_PREFIX) {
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

pub(super) fn check_connectivity(nodes: &BTreeMap<String, Node>, reasons: &mut BTreeSet<&'static str>) {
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
