//! How execution gets from one symbol to another, or from an entry point to a symbol.

use std::collections::HashSet;

use super::cap;
use super::is_zero;
use super::reach::ReachLimits;
use super::reach::Reached;
use super::reach::RUNS_ON_LOAD;
use super::reach::entry_reason;
use super::reach::may_have_unseen_users;
use super::reach::module_level_uses;
use super::reach::users;
use super::reach::uses;
use super::reach::walk;
use super::select::SelectError;
use super::select::select;
use crate::graph::Confidence;
use crate::graph::Edge;
use crate::graph::Graph;
use crate::graph::Sym;

const LIMITS: ReachLimits = ReachLimits { depth: 40, symbols: 40_000 };
/// Long paths share most of their steps, so a few tell the story.
const ROOTS: usize = 4;

#[derive(serde::Serialize)]
pub struct Paths {
    /// False only after the whole reachable part was walked and every use of the target is known.
    pub reachable: Option<bool>,
    pub paths: Vec<Path>,
    #[serde(skip_serializing_if = "is_zero")]
    pub paths_omitted: usize,
    /// Symbols the walk visited.
    pub visited: usize,
    /// Set when the answer depends on uses that match by name only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub needs_name_only_links: bool,
}

#[derive(serde::Serialize)]
pub struct Path {
    /// Why nothing in the tree has to call the first step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<&'static str>,
    /// First to last: `caller path:line of the call`.
    pub steps: Vec<String>,
}

/// With `from`, the shortest path from it to `to`. Without, one path from each entry point.
pub fn paths(graph: &Graph, from: Option<&str>, to: &str, tests: bool) -> Result<Paths, SelectError> {
    let targets = select(graph, to, None)?;
    match from {
        Some(from) => {
            let sources = select(graph, from, None)?;
            Ok(between(graph, &sources, &targets))
        }
        None => Ok(from_entries(graph, &targets, tests)),
    }
}

fn between(graph: &Graph, sources: &[Sym], targets: &[Sym]) -> Paths {
    let wanted: HashSet<Sym> = targets.iter().copied().collect();
    let unseen = targets.iter().any(|sym| may_have_unseen_users(graph, *sym));
    let mut visited = 0;
    // Prefer a path whose every step is certain; only then accept matches by name.
    for resolved_only in [true, false] {
        let reached = walk(graph, sources, LIMITS, resolved_only, uses);
        visited = reached.order.len();
        let hit = reached.order.iter().copied().find(|sym| wanted.contains(sym) && !sources.contains(sym));
        if let Some(hit) = hit {
            let mut trail = reached.trail(hit);
            trail.reverse();
            return Paths {
                reachable: Some(true),
                paths: vec![Path { starts_at: None, steps: downward(graph, &trail) }],
                paths_omitted: 0,
                visited,
                needs_name_only_links: !resolved_only,
            };
        }
        if !resolved_only {
            return Paths {
                reachable: (!reached.cut && !unseen).then_some(false),
                paths: Vec::new(),
                paths_omitted: 0,
                visited,
                needs_name_only_links: false,
            };
        }
    }
    Paths { reachable: None, paths: Vec::new(), paths_omitted: 0, visited, needs_name_only_links: false }
}

/// `trail` runs from the source to the target; each item holds the edge that led to it.
fn downward(graph: &Graph, trail: &[(Sym, Option<Edge>)]) -> Vec<String> {
    let mut steps = Vec::new();
    for (index, (sym, _)) in trail.iter().enumerate() {
        let next = trail.get(index + 1).map(|(_, edge)| *edge);
        steps.push(step_text(graph, *sym, next));
    }
    steps
}

fn step_text(graph: &Graph, sym: Sym, next: Option<Option<Edge>>) -> String {
    let path = &graph.file(sym).path;
    let name = graph.short_name(sym);
    match next {
        // The line of the call is where a reader continues.
        Some(Some(edge)) => {
            let doubt = if edge.confidence == Confidence::Candidate { " (by name only)" } else { "" };
            format!("{name} {path}:{}{doubt}", graph.reference(edge).line)
        }
        Some(None) => format!("{name} {path}:{} (implemented by)", graph.symbol(sym).name_line),
        None => format!("{name} {path}:{}", graph.symbol(sym).name_line),
    }
}

fn from_entries(graph: &Graph, targets: &[Sym], tests: bool) -> Paths {
    let upward = |graph: &Graph, sym: Sym| {
        let mut steps = users(graph, sym, true);
        steps.retain(|step| tests || !graph.is_test(step.to));
        steps
    };
    let mut reached = walk(graph, targets, LIMITS, true, upward);
    let mut needs_name_only_links = false;
    let has_entry = |reached: &Reached| roots(graph, reached, tests).iter().any(|(_, reason)| reason.is_some());
    let mut unsure = reached.cut || targets.iter().any(|sym| may_have_unseen_users(graph, *sym));
    if !has_entry(&reached) {
        let wider = walk(graph, targets, LIMITS, false, upward);
        unsure |= wider.cut;
        if has_entry(&wider) {
            needs_name_only_links = true;
            reached = wider;
        }
    }
    let mut found = roots(graph, &reached, tests);
    let reachable = if found.iter().any(|(_, reason)| reason.is_some()) {
        Some(true)
    } else {
        (!unsure).then_some(false)
    };
    let paths_omitted = cap(&mut found, ROOTS);
    let paths = found
        .into_iter()
        .map(|(root, reason)| {
            let trail = reached.trail(root);
            let steps = trail
                .iter()
                .enumerate()
                .map(|(index, (sym, edge))| step_text(graph, *sym, (index + 1 < trail.len()).then_some(*edge)))
                .collect();
            Path { starts_at: Some(reason.unwrap_or("nothing in the index uses this")), steps }
        })
        .collect();
    Paths { reachable, paths, paths_omitted, visited: reached.order.len(), needs_name_only_links }
}

/// Entry points among the reached symbols, then symbols without any user, nearest first.
fn roots(graph: &Graph, reached: &Reached, tests: bool) -> Vec<(Sym, Option<&'static str>)> {
    let mut found: Vec<(Sym, Option<&'static str>)> = reached
        .order
        .iter()
        .filter_map(|&sym| {
            let reason = entry_reason(graph, sym);
            if reason.is_some() && (tests || !graph.is_test(sym)) {
                return Some((sym, reason));
            }
            if module_level_uses(graph, sym).any(|edge| tests || !graph.files[edge.file as usize].test) {
                return Some((sym, Some(RUNS_ON_LOAD)));
            }
            let unused = graph.incoming(sym).is_empty()
                && graph.implements(sym).is_none_or(|base| graph.incoming(base).is_empty());
            (unused && reason.is_none()).then_some((sym, None))
        })
        .collect();
    found.sort_by_key(|(_, reason)| reason.is_none());
    found
}
