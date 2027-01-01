//! Walks the graph across several steps: who reaches a symbol, and what it reaches.

use std::collections::HashMap;
use std::collections::VecDeque;

use crate::facts::SymbolKind;
use crate::graph::Confidence;
use crate::graph::Edge;
use crate::graph::Graph;
use crate::graph::Sym;

/// How far a walk goes.
#[derive(Clone, Copy, Debug)]
pub struct ReachLimits {
    pub depth: u32,
    pub symbols: usize,
}

/// One step from a symbol to another one that uses it, or that it uses.
#[derive(Clone, Copy)]
pub(super) struct Step {
    pub(super) to: Sym,
    /// `None` for the step between a base member and its implementation.
    pub(super) edge: Option<Edge>,
}

/// What a walk found, in the order of distance.
pub(super) struct Reached {
    pub(super) order: Vec<Sym>,
    /// Distance and the step that first led here; the start symbols have none.
    pub(super) steps: HashMap<Sym, (u32, Option<(Sym, Step)>)>,
    /// The walk stopped at a limit.
    pub(super) cut: bool,
}

/// The symbols that stop working as before when `sym` changes: its users, the
/// implementations of a base member, and the types that hold a field.
pub(super) fn users(graph: &Graph, sym: Sym, calls_only: bool) -> Vec<Step> {
    let target = graph.symbol(sym).kind;
    let mut steps: Vec<Step> = graph
        .incoming(sym)
        .iter()
        .filter(|edge| !calls_only || !target.is_callable() || Graph::runs(graph.reference(**edge).kind, target))
        .filter_map(|edge| graph.source_of(*edge).map(|to| Step { to, edge: Some(*edge) }))
        .collect();
    if let Some(base) = graph.implements(sym) {
        // A caller that names the base member may run this implementation.
        steps.extend(
            graph
                .incoming(base)
                .iter()
                .filter_map(|edge| graph.source_of(*edge).map(|to| Step { to, edge: Some(*edge) })),
        );
    }
    steps.retain(|step| step.to != sym);
    steps
}

/// What the body of `sym` uses, and what a base member can run.
pub(super) fn uses(graph: &Graph, sym: Sym) -> Vec<Step> {
    let mut steps: Vec<Step> = graph
        .outgoing(sym)
        .iter()
        .filter(|edge| {
            let target = graph.symbol(edge.to).kind;
            !matches!(target, SymbolKind::Field | SymbolKind::Module) || graph.symbol(edge.to).owner.is_none()
        })
        .map(|edge| Step { to: edge.to, edge: Some(*edge) })
        .collect();
    steps.extend(graph.implementations(sym).iter().map(|to| Step { to: *to, edge: None }));
    // Items declared inside a function run as part of it.
    steps.retain(|step| step.to != sym);
    steps
}

/// Breadth-first from `starts`. `follow` lists the neighbours of a symbol.
pub(super) fn walk(
    graph: &Graph,
    starts: &[Sym],
    limits: ReachLimits,
    resolved_only: bool,
    follow: impl Fn(&Graph, Sym) -> Vec<Step>,
) -> Reached {
    let mut reached = Reached { order: Vec::new(), steps: HashMap::new(), cut: false };
    let mut pending = VecDeque::new();
    for &start in starts {
        if reached.steps.insert(start, (0, None)).is_none() {
            reached.order.push(start);
            pending.push_back(start);
        }
    }
    while let Some(sym) = pending.pop_front() {
        let distance = reached.steps.get(&sym).map_or(0, |(distance, _)| *distance);
        let steps = follow(graph, sym);
        if distance >= limits.depth {
            reached.cut |= steps.iter().any(|step| !reached.steps.contains_key(&step.to));
            continue;
        }
        for step in steps {
            if resolved_only && step.edge.is_some_and(|edge| edge.confidence == Confidence::Candidate) {
                continue;
            }
            if reached.steps.contains_key(&step.to) {
                continue;
            }
            if reached.order.len() >= limits.symbols {
                reached.cut = true;
                return reached;
            }
            reached.steps.insert(step.to, (distance + 1, Some((sym, step))));
            reached.order.push(step.to);
            pending.push_back(step.to);
        }
    }
    reached
}

impl Reached {
    /// The steps from `sym` back to the start of the walk, nearest first.
    pub(super) fn trail(&self, sym: Sym) -> Vec<(Sym, Option<Edge>)> {
        let mut trail = vec![(sym, None)];
        let mut current = sym;
        while let Some((_, Some((previous, step)))) = self.steps.get(&current) {
            if let Some(last) = trail.last_mut() {
                last.1 = step.edge;
            }
            trail.push((*previous, None));
            current = *previous;
        }
        trail
    }
}

/// Uses in code outside any symbol, which runs when its module loads: the last line of a
/// script, or the callback of a JavaScript test.
pub(super) fn module_level_uses(graph: &Graph, sym: Sym) -> impl Iterator<Item = Edge> + '_ {
    let target = graph.symbol(sym).kind;
    let base = graph.implements(sym).map_or(&[][..], |base| graph.incoming(base));
    graph
        .incoming(sym)
        .iter()
        .chain(base)
        .copied()
        .filter(move |edge| Graph::runs(graph.reference(*edge).kind, target) && graph.source_of(*edge).is_none())
}

pub(super) const RUNS_ON_LOAD: &str = "used when a module loads";

/// Whether a use somewhere has the same name but an unknown receiver, so that
/// finding no way to the symbol proves nothing.
pub(super) fn may_have_unseen_users(graph: &Graph, sym: Sym) -> bool {
    graph.unlinked.contains_key(graph.name(sym))
}

/// Why something outside the indexed source can run a symbol that nothing inside uses.
pub(super) fn entry_reason(graph: &Graph, sym: Sym) -> Option<&'static str> {
    let symbol = graph.symbol(sym);
    if symbol.entry {
        Some("entry point")
    } else if symbol.test {
        Some("test")
    } else if graph.external_contract.contains(&sym) {
        Some("called through an external trait or base class")
    } else {
        None
    }
}
