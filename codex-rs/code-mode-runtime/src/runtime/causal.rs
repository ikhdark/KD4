//! Bounded async provenance, not a scheduler or an interpretation of JS source.
//! Private promise IDs and weak settlement probes do not retain JS results.
//! The intrinsic aggregate algorithms run on the original arguments. Only
//! proven member reactions can supply aggregate edges; unsupported shapes
//! and retention loss stay unknown. Timestamps never create an edge.

mod aggregates;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::RuntimeState;
pub(super) use aggregates::aggregate;

const LIMIT: usize = 8192;
const AGGREGATE_DEPTH: usize = 16;
const WALK_STEPS: usize = LIMIT;
const MAX_PREDECESSORS: usize = 128;
const MAX_GRAPH_NESTING: usize = 32;

type Frontier = Arc<[String]>;

#[derive(Clone, Copy)]
enum AggregateKind {
    All,
    AllSettled,
    Race,
    Any,
}

enum Aggregate {
    Unknown,
    Pending {
        kind: AggregateKind,
        // Exact reaction promise IDs bound during builtin registration.
        // A primitive has a reaction but no tool dependency.
        reactions: BTreeMap<usize, Option<usize>>,
        probe: Option<v8::Weak<v8::Promise>>,
    },
    Consumed(Vec<usize>),
}

struct Settlement {
    aggregate: usize,
    reaction: usize,
    probe: v8::Weak<v8::Promise>,
}

struct Reaction {
    previous: Option<usize>,
    settlements: Vec<Settlement>,
}

struct Walk {
    remaining: usize,
    memo: BTreeMap<(usize, usize), Option<Vec<String>>>,
}

impl Walk {
    fn step(&mut self) -> Option<()> {
        self.remaining = self.remaining.checked_sub(1)?;
        Some(())
    }
}

#[derive(Default)]
struct Promise {
    parent: Option<usize>,
    tool: Option<String>,
    helper: Option<String>,
    graph: Option<String>,
    aggregate: Option<Aggregate>,
}

struct Graph {
    nodes: Vec<GraphNode>,
    entry: Option<Frontier>,
    parent: Option<GraphContext>,
    completed: Option<Frontier>,
}

struct GraphNode {
    deps: Vec<u8>,
    calls: Option<Vec<String>>,
    finished: bool,
    frontier: Option<Frontier>,
}

#[derive(Clone)]
struct GraphContext {
    graph: String,
    index: u8,
}

fn graph_context(context: &str) -> Option<(&str, u8)> {
    let (graph, node) = context.split_once('/')?;
    if !graph.starts_with("graph-") {
        return None;
    }
    let index = node.split_once(':').map_or(node, |(index, _)| index);
    Some((graph, index.parse().ok()?))
}

#[derive(Default)]
pub(super) struct Capture {
    key: Option<v8::Global<v8::Private>>,
    promises: Vec<Promise>,
    current: Option<usize>,
    stack: Vec<Reaction>,
    received: u64,
    dropped: bool,
    graphs: BTreeMap<String, Graph>,
    graph_nodes: usize,
    helpers: BTreeMap<String, Option<Vec<String>>>,
    helper_calls: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    helper_graphs: BTreeMap<String, GraphContext>,
    waking: Option<String>,
}

impl Capture {
    /// The nested result whose delivery is running the current reaction chain.
    pub(super) fn waking(&mut self, id: Option<&str>) { self.waking = id.map(str::to_owned); }

    pub(super) fn helper(&mut self, id: String, context: Option<&str>) {
        if self.dropped { return; }
        if self.helpers.len() >= 1024 { self.dropped = true; return; }
        let predecessors = self.context_predecessors(context);
        if let Some(parent) = self.enclosing_graph(context) {
            self.helper_graphs.insert(id.clone(), parent);
        }
        self.helpers.insert(id, predecessors);
    }

    // All batch readbacks wait for the same committed patch, not each other.
    pub(super) fn helper_fork_after_patch(&mut self, group: &str) {
        if self.dropped { return; }
        let Some(root) = self.helpers.get_mut(group) else {
            return;
        };
        if root.is_some() {
            *root = self.helper_calls.get(group)
                .filter(|branches| branches.len() == 1)
                .and_then(|branches| branches.get("0"))
                .filter(|calls| calls.len() == 1)
                .cloned();
        }
    }

    fn helper_predecessors(&self, context: &str) -> Option<Vec<String>> {
        if self.dropped { return None; }
        let (group, branch) = context.rsplit_once('/')?;
        let root = self.helpers.get(group)?.as_ref()?;
        Some(self.helper_calls.get(group).and_then(|calls| calls.get(branch)).unwrap_or(root).clone())
    }

    fn helper_join(&self, group: &str) -> Option<Vec<String>> {
        if self.dropped { return None; }
        let root = self.helpers.get(group)?.as_ref()?;
        let Some(branches) = self.helper_calls.get(group) else { return Some(root.clone()); };
        let result = branches.values().flatten().cloned().collect::<BTreeSet<_>>();
        (result.len() <= MAX_PREDECESSORS).then(|| result.into_iter().collect())
    }

    fn enclosing_graph(&self, context: Option<&str>) -> Option<GraphContext> {
        let context = context?;
        if context.starts_with("helper-") {
            let (group, _) = context.rsplit_once('/')?;
            return self.helper_graphs.get(group).cloned();
        }
        let (graph, index) = graph_context(context)?;
        self.graphs.get(graph)?.nodes.get(usize::from(index))?;
        Some(GraphContext { graph: graph.to_owned(), index })
    }

    fn context_predecessors(&self, context: Option<&str>) -> Option<Vec<String>> {
        if self.dropped { return None; }
        if let Some(context) = context {
            if context.starts_with("helper-") {
                return self.helper_predecessors(context);
            }
            if let Some((id, index)) = graph_context(context) {
                let graph = self.graphs.get(id)?;
                let node = graph.nodes.get(usize::from(index))?;
                // On subsequent calls only the promise reaction may prove
                // which earlier result, if any, was consumed.
                if !node.finished && node.calls.as_ref()?.is_empty() {
                    return Self::graph_inputs(graph, node).map(|frontier| frontier.to_vec());
                }
            }
        }
        self.predecessors()
    }

    pub(super) fn graph(&mut self, id: &str, deps: Vec<Vec<u8>>, context: Option<&str>) {
        if self.dropped { return; }
        if self.graph_nodes + deps.len() > LIMIT {
            self.dropped = true;
            return;
        }
        self.graph_nodes += deps.len();
        let entry = self.context_predecessors(context).map(Frontier::from);
        let parent = self.enclosing_graph(context);
        self.graphs.insert(id.to_owned(), Graph {
            nodes: deps.into_iter().map(|deps| GraphNode {
                deps, calls: Some(Vec::new()), finished: false, frontier: None,
            }).collect(),
            entry,
            parent,
            completed: None,
        });
    }

    fn merge_frontiers<'a>(
        frontiers: impl IntoIterator<Item = Option<&'a Frontier>>,
    ) -> Option<Frontier> {
        let mut tools = BTreeSet::new();
        for frontier in frontiers {
            tools.extend(frontier?.iter());
            if tools.len() > MAX_PREDECESSORS { return None; }
        }
        Some(tools.into_iter().cloned().collect::<Vec<_>>().into())
    }

    fn graph_inputs(graph: &Graph, node: &GraphNode) -> Option<Frontier> {
        match node.deps.as_slice() {
            [] => graph.entry.clone(),
            [dep] => graph.nodes.get(usize::from(*dep))?.frontier.clone(),
            deps => Self::merge_frontiers(deps.iter().map(|&dep| {
                graph.nodes.get(usize::from(dep))?.frontier.as_ref()
            })),
        }
    }

    pub(super) fn graph_finished(&mut self, id: &str, index: u8) {
        if self.dropped { return; }
        let Some(graph) = self.graphs.get_mut(id) else { return; };
        let i = usize::from(index);
        let Some(node) = graph.nodes.get(i) else { return; };
        let inputs = node.calls.as_ref().filter(|calls| calls.is_empty())
            .and_then(|_| Self::graph_inputs(graph, node));
        let node = &mut graph.nodes[i];
        if node.finished { return; }
        node.finished = true;
        node.frontier = match node.calls.take() {
            Some(calls) if calls.is_empty() => inputs,
            Some(calls) => Some(calls.into()),
            None => None,
        };
    }

    pub(super) fn graph_finished_all(&mut self, id: &str) {
        if self.dropped { return; }
        let Some(graph) = self.graphs.get_mut(id) else { return; };
        // Skipped nodes never entered. Summarize the completed leaves rather
        // than making all prior nodes (including ancestors) direct predecessors.
        let mut consumed = [false; 256];
        for node in graph.nodes.iter().filter(|node| node.finished) {
            for &dep in &node.deps {
                consumed[usize::from(dep)] = true;
            }
        }
        let mut leaves = graph.nodes.iter().zip(consumed)
            .filter(|(node, consumed)| node.finished && !*consumed)
            .map(|(node, _)| node.frontier.as_ref());
        graph.completed = leaves.next().and_then(|first| {
            Self::merge_frontiers(std::iter::once(first).chain(leaves))
        });
    }

    fn graph_call(&mut self, mut context: GraphContext, id: &str) {
        for _ in 0..MAX_GRAPH_NESTING {
            let Some(graph) = self.graphs.get_mut(&context.graph) else { return; };
            let Some(node) = graph.nodes.get_mut(usize::from(context.index)) else { return; };
            if node.finished { return; }
            if let Some(calls) = &mut node.calls {
                if calls.len() == MAX_PREDECESSORS {
                    node.calls = None;
                } else {
                    calls.push(id.to_owned());
                }
            }
            // An executing nested graph is part of its still-running ancestor
            // node, just as an owned file helper is part of its enclosing node.
            let Some(parent) = &graph.parent else { return; };
            context = parent.clone();
        }
        self.dropped = true;
    }

    pub(super) fn result_received(&mut self) { self.received = self.received.saturating_add(1); }

    fn predecessors(&self) -> Option<Vec<String>> {
        if self.dropped { return None; }
        // Before any tool result arrives there cannot be a result-consumption
        // dependency on another nested tool. All such calls form root forks.
        if self.received == 0 { return Some(Vec::new()); }
        self.walk(self.current, 0, &mut Walk { remaining: WALK_STEPS, memo: BTreeMap::new() })
    }

    fn walk(&self, start: Option<usize>, depth: usize, walk: &mut Walk) -> Option<Vec<String>> {
        let mut next = start;
        let mut path = Vec::new();
        let result = loop {
            walk.step()?;
            let Some(id) = next else { break None; };
            let key = (id, depth);
            if let Some(result) = walk.memo.get(&key) { break result.clone(); }
            // The same key reached while still visiting it is a cycle.
            walk.memo.insert(key, None);
            path.push(key);
            let Some(row) = self.promises.get(id) else { break None; };
            if let Some(tool) = &row.tool { break Some(vec![tool.clone()]); }
            if let Some(helper) = &row.helper { break self.helper_join(helper); }
            if let Some(graph) = &row.graph {
                break self.graphs.get(graph).and_then(|graph| graph.completed.as_deref())
                    .map(<[String]>::to_vec);
            }
            if let Some(aggregate) = &row.aggregate {
                break self.aggregate_join(aggregate, depth, walk);
            }
            next = row.parent;
        };
        for key in path {
            walk.memo.insert(key, result.clone());
        }
        result
    }

    fn aggregate_join(&self, aggregate: &Aggregate, depth: usize, walk: &mut Walk) -> Option<Vec<String>> {
        if depth >= AGGREGATE_DEPTH { return None; }
        let Aggregate::Consumed(members) = aggregate else { return None; };
        let mut result = BTreeSet::new();
        for &member in members {
            walk.step()?;
            result.extend(self.walk(Some(member), depth + 1, walk)?);
            if result.len() > MAX_PREDECESSORS { return None; }
        }
        Some(result.into_iter().collect())
    }

    fn resolving(&mut self, aggregate: Option<usize>) {
        let Some(aggregate) = aggregate else { return; };
        let Some(row) = self.promises.get_mut(aggregate) else { return; };
        let Some(Aggregate::Pending { reactions, probe, .. }) = row.aggregate.as_mut() else { return; };
        let (Some(frame), Some(reaction), Some(probe)) =
            (self.stack.last_mut(), self.current, probe.take())
        else {
            // A second Resolve in the same job can be an abrupt thenable
            // lookup, not the rejection arm of the combinator.
            row.aggregate = Some(Aggregate::Unknown);
            return;
        };
        if reactions.contains_key(&reaction) {
            frame.settlements.push(Settlement { aggregate, reaction, probe });
        } else {
            row.aggregate = Some(Aggregate::Unknown);
        }
    }

    fn settled(&mut self, token: Settlement, state: Option<v8::PromiseState>) {
        use v8::PromiseState::{Fulfilled, Rejected};
        use AggregateKind::{All, AllSettled, Any, Race};
        let Some(row) = self.promises.get_mut(token.aggregate) else { return; };
        let Some(Aggregate::Pending { kind, reactions, .. }) = row.aggregate.as_ref() else { return; };
        row.aggregate = Some(match (kind, state) {
            (All | AllSettled, Some(Fulfilled)) | (Any, Some(Rejected)) =>
                Aggregate::Consumed(reactions.values().flatten().copied().collect()),
            (All, Some(Rejected)) | (Any, Some(Fulfilled)) | (Race, Some(Fulfilled | Rejected)) =>
                Aggregate::Consumed(reactions[&token.reaction].into_iter().collect()),
            // Resolve ran, but the promise was not observably settled in
            // that exact reaction. Do not assign thenable adoption by guess.
            _ => Aggregate::Unknown,
        });
    }
}

pub(super) fn install(scope: &mut v8::PinScope<'_, '_>) {
    let key = v8::Private::new(scope, None);
    let key = v8::Global::new(scope, key);
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() { state.causal.key = Some(key); }
}

fn identity(scope: &mut v8::PinScope<'_, '_>, promise: v8::Local<'_, v8::Promise>) -> Option<usize> {
    let key = v8::Local::new(scope, scope.get_slot::<RuntimeState>()?.causal.key.as_ref()?);
    let value = promise.get_private(scope, key)?;
    v8::Local::<v8::Uint32>::try_from(value).ok().map(|value| value.value() as usize)
}

// V8 calls this on the isolate's own thread. It never polls, logs, takes a host
// lock, touches user properties, or retains a JS promise/result. Private numeric
// tags and bounded Rust metadata cannot extend a tool result's JS lifetime.
pub(super) unsafe extern "C" fn promise_hook(
    kind: v8::PromiseHookType, promise: v8::Local<v8::Promise>, parent: v8::Local<v8::Value>,
) {
    v8::callback_scope!(unsafe scope, promise);
    if scope.get_slot::<RuntimeState>().is_none() { return; }
    match kind {
        v8::PromiseHookType::Init => {
            let parent = v8::Local::<v8::Promise>::try_from(parent).ok()
                .and_then(|parent| identity(scope, parent));
            let Some(state) = scope.get_slot_mut::<RuntimeState>() else { return; };
            if state.causal.promises.len() >= LIMIT { state.causal.dropped = true; return; }
            let id = state.causal.promises.len();
            state.causal.promises.push(Promise { parent, ..Promise::default() });
            // End the mutable runtime-state borrow before borrowing the isolate
            // to create a local handle. The key lookup itself is read-only.
            let Some(key) = scope.get_slot::<RuntimeState>()
                .and_then(|state| state.causal.key.as_ref()) else { return; };
            let key = v8::Local::new(scope, key);
            let value = v8::Integer::new_from_unsigned(scope, id as u32);
            if promise.set_private(scope, key, value.into()) != Some(true)
                && let Some(state) = scope.get_slot_mut::<RuntimeState>() { state.causal.dropped = true; }
        }
        v8::PromiseHookType::Before => {
            let id = identity(scope, promise);
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                if state.causal.stack.len() >= LIMIT { state.causal.dropped = true; return; }
                state.causal.stack.push(Reaction { previous: state.causal.current, settlements: Vec::new() });
                state.causal.current = id;
            }
        }
        v8::PromiseHookType::After => {
            if let Some(frame) = scope.get_slot_mut::<RuntimeState>().and_then(|state| {
                let frame = state.causal.stack.pop()?;
                state.causal.current = frame.previous;
                Some(frame)
            }) {
                for probe in frame.settlements {
                    let outcome = probe.probe.to_local(scope).map(|promise| promise.state());
                    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                        state.causal.settled(probe, outcome);
                    }
                }
            }
        }
        v8::PromiseHookType::Resolve => {
            // Fires before the state change, for resolve and reject alike.
            let id = identity(scope, promise);
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() { state.causal.resolving(id); }
        }
    }
}

pub(super) fn tool(
    scope: &mut v8::PinScope<'_, '_>, promise: v8::Local<'_, v8::Promise>, id: &str,
) -> Option<Vec<String>> {
    let index = identity(scope, promise);
    let context = scope.get_continuation_preserved_embedder_data();
    let context = v8::Local::<v8::String>::try_from(context).ok()
        .map(|value| value.to_rust_string_lossy(scope));
    let state = scope.get_slot_mut::<RuntimeState>()?;
    if !index.is_some_and(|index| index < state.causal.promises.len()) {
        state.causal.dropped = true;
    }
    let predecessors = state.causal.context_predecessors(context.as_deref());
    if !state.causal.dropped {
        if let Some((group, branch)) = context.as_deref()
            .filter(|context| context.starts_with("helper-"))
            .and_then(|context| context.rsplit_once('/'))
            && state.causal.helpers.contains_key(group)
        {
            // Owned read/recovery actions dispatch exactly one native operation.
            // The next action in this branch awaits this operation first.
            state.causal.helper_calls.entry(group.to_owned()).or_default()
                .insert(branch.to_owned(), vec![id.to_owned()]);
        }
        if let Some(context) = state.causal.enclosing_graph(context.as_deref()) {
            state.causal.graph_call(context, id);
        }
    }
    if let Some(row) = index.and_then(|index| state.causal.promises.get_mut(index)) {
        // The returned native promise identifies exactly this operation. Its
        // own predecessor edges travel with this dispatch, not future receipts.
        row.tool = Some(id.to_owned());
        row.parent = None;
    }
    let proven = if state.causal.dropped { None } else { predecessors };
    // The microtask queue is empty between deliveries, so a dispatch made
    // while one result is delivered ran in that result's reaction chain even
    // when the promise shape is unproven.
    proven.or_else(|| state.causal.waking.clone().filter(|waking| waking != id).map(|waking| vec![waking]))
}

pub(super) fn bind_helper(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>, group: String) {
    let index = v8::Local::<v8::Promise>::try_from(value).ok().and_then(|promise| identity(scope, promise));
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        if let Some(row) = index.and_then(|index| state.causal.promises.get_mut(index)) {
            row.helper = Some(group);
            row.parent = None;
        } else { state.causal.dropped = true; }
    }
}

pub(super) fn bind_graph(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>, graph: String) {
    let index = v8::Local::<v8::Promise>::try_from(value).ok().and_then(|promise| identity(scope, promise));
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        if let Some(row) = index.and_then(|index| state.causal.promises.get_mut(index)) {
            row.graph = Some(graph);
            row.parent = None;
        } else { state.causal.dropped = true; }
    }
}

/// Inspect an own descriptor field without reading the target property. This
/// must only be used on ordinary objects (callers exclude user proxies).
pub(super) fn descriptor_field<'s>(
    scope: &mut v8::PinScope<'s, '_>, object: v8::Local<'s, v8::Object>,
    key: v8::Local<'s, v8::Name>, field: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let descriptor = v8::Local::<v8::Object>::try_from(object.get_own_property_descriptor(scope, key)?).ok()?;
    let field = v8::String::new(scope, field)?;
    if descriptor.has_own_property(scope, field.into()) != Some(true) { return None; }
    descriptor.get(scope, field.into())
}
