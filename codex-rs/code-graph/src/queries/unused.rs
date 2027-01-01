//! Declarations that no entry point, test or outside caller can reach.

use std::collections::HashMap;
use std::collections::HashSet;

use super::cap;
use super::is_zero;
use super::reach::entry_reason;
use super::select::SelectError;
use super::select::in_path;
use super::sites::span;
use crate::facts::SymbolKind;
use crate::facts::Visibility;
use crate::graph::Graph;
use crate::graph::Sym;

const ROWS: usize = 120;

#[derive(serde::Serialize)]
pub struct Unused {
    /// Nothing uses these, and nothing outside the tree can.
    pub unreachable: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub unreachable_omitted: usize,
    /// Nothing in the tree reaches these either, but they are public: code outside it may.
    pub public_without_users: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub public_without_users_omitted: usize,
    /// Used, but only by code that is itself unreachable: gone once that code is.
    #[serde(skip_serializing_if = "is_zero")]
    pub used_only_by_unreachable: usize,
    /// Only tests reach these.
    pub used_only_by_tests: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub used_only_by_tests_omitted: usize,
    /// Left out of the lists: some code uses a name like theirs, but not provably them.
    pub uncertain: usize,
}

pub fn unused(graph: &Graph, paths: &[String]) -> Result<Unused, SelectError> {
    for path in paths {
        let path = path.replace('\\', "/");
        if !graph.files.iter().any(|file| in_path(&file.path, &path)) {
            return Err(SelectError::UnknownPath { path });
        }
    }
    let live = reachable(graph, false);
    let live_with_tests = reachable(graph, true);
    let mut answer = Unused {
        unreachable: Vec::new(),
        unreachable_omitted: 0,
        public_without_users: Vec::new(),
        public_without_users_omitted: 0,
        used_only_by_unreachable: 0,
        used_only_by_tests: Vec::new(),
        used_only_by_tests_omitted: 0,
        uncertain: 0,
    };
    let mentioned = mentioned_elsewhere(graph, &live);
    for sym in graph.symbols() {
        let file = graph.file(sym);
        let wanted = paths.is_empty() || paths.iter().any(|path| in_path(&file.path, &path.replace('\\', "/")));
        if !wanted || live.contains(&sym) || graph.is_test(sym) || !reportable(graph, sym) {
            continue;
        }
        let row = format!("{} {} {}", kind(graph, sym), graph.short_name(sym), span(graph, sym));
        if live_with_tests.contains(&sym) {
            answer.used_only_by_tests.push(row);
        } else if mentioned.contains(&sym) {
            answer.uncertain += 1;
        } else if graph.incoming(sym).iter().any(|edge| graph.source_of(*edge) != Some(sym)) {
            answer.used_only_by_unreachable += 1;
        } else if graph.symbol(sym).visibility == Visibility::Public {
            answer.public_without_users.push(row);
        } else {
            answer.unreachable.push(row);
        }
    }
    answer.unreachable_omitted = cap(&mut answer.unreachable, ROWS);
    answer.public_without_users_omitted = cap(&mut answer.public_without_users, ROWS);
    answer.used_only_by_tests_omitted = cap(&mut answer.used_only_by_tests, ROWS);
    Ok(answer)
}

fn kind(graph: &Graph, sym: Sym) -> String {
    format!("{:?}", graph.symbol(sym).kind).to_lowercase()
}

/// Serialization and pattern matching use fields and variants in ways no edge shows.
pub(super) fn reportable(graph: &Graph, sym: Sym) -> bool {
    let symbol = graph.symbol(sym);
    !matches!(symbol.kind, SymbolKind::Field | SymbolKind::Variant | SymbolKind::Module)
        && symbol.implements.is_none()
        // A member of a dead type is reported through the type.
        && graph.owner_type.get(&sym).is_none_or(|owner| graph.symbol(*owner).kind != SymbolKind::Trait)
}

/// Symbols outside `live` that are imported somewhere, or whose name some other code uses
/// without a link to them.
fn mentioned_elsewhere(graph: &Graph, live: &HashSet<Sym>) -> HashSet<Sym> {
    let mut wanted: HashMap<&str, Vec<Sym>> = HashMap::new();
    for sym in graph.symbols().filter(|sym| !live.contains(sym)) {
        wanted.entry(graph.name(sym)).or_default().push(sym);
    }
    let mut linked: HashSet<(u32, u32)> = HashSet::new();
    linked.extend(graph.incoming.iter().map(|edge| (edge.file, edge.reference)));
    let mut mentioned: HashSet<Sym> = graph.imported_at.keys().copied().filter(|sym| !live.contains(sym)).collect();
    for (index, file) in graph.files.iter().enumerate() {
        for (position, reference) in file.facts.references.iter().enumerate() {
            let Some(symbols) = wanted.get(file.facts.name(reference.name)) else { continue };
            if linked.contains(&(index as u32, position as u32)) {
                continue;
            }
            let within = reference.scope.map(|scope| file.first_symbol + scope);
            mentioned.extend(symbols.iter().copied().filter(|sym| within != Some(*sym)));
        }
    }
    mentioned
}

/// Everything that entry points and module-level code can reach, counting uses by name.
fn reachable(graph: &Graph, tests: bool) -> HashSet<Sym> {
    let mut live = HashSet::new();
    let mut pending: Vec<Sym> = graph
        .symbols()
        .filter(|sym| (tests || !graph.is_test(*sym)) && entry_reason(graph, *sym).is_some())
        .collect();
    // Code outside any symbol runs when its module loads.
    for edge in &graph.incoming {
        let file = &graph.files[edge.file as usize];
        if graph.reference(*edge).scope.is_none() && (tests || !file.test) {
            pending.push(edge.to);
        }
    }
    while let Some(sym) = pending.pop() {
        if !live.insert(sym) {
            continue;
        }
        pending.extend(graph.outgoing(sym).iter().map(|edge| edge.to));
        pending.extend(graph.implementations(sym));
        // A member keeps its type alive, and a used trait member keeps the contract.
        pending.extend(graph.owner_type.get(&sym));
        pending.extend(graph.implements(sym));
    }
    live
}
