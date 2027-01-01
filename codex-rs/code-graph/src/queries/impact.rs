//! What a change reaches: direct users, everything above them, packages and tests.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use super::cap;
use super::changed_symbols::ChangeKind;
use super::changed_symbols::ChangedFiles;
use super::changed_symbols::Compared;
use super::changed_symbols::FileVersions;
use super::changed_symbols::compare;
use super::is_zero;
use super::reach::ReachLimits;
use super::reach::RUNS_ON_LOAD;
use super::reach::entry_reason;
use super::reach::may_have_unseen_users;
use super::reach::module_level_uses;
use super::reach::users;
use super::reach::uses;
use super::reach::walk;
use super::select::SelectError;
use super::select::select;
use super::sites::FileUses;
use super::sites::group;
use super::sites::label;
use super::sites::sites;
use super::stale_uses::StaleUses;
use super::stale_uses::find;
use super::stale_uses::former;
use super::stale_uses::names_to_follow;
use crate::facts::SymbolKind;
use crate::graph::Graph;
use crate::graph::Sym;
use crate::index::Index;
use crate::index::IndexError;
use crate::index::Snapshot;

const CHANGED: usize = 40;
const USES: usize = 24;
const TESTS: usize = 16;
const ENTRIES: usize = 12;
const COMPARE_LIMIT: Duration = Duration::from_secs(10);
const DEFAULT_DEPTH: u32 = 12;
const REACHED: usize = 20_000;

#[derive(serde::Serialize)]
pub struct Impact {
    pub changed: Vec<ChangedImpact>,
    #[serde(skip_serializing_if = "is_zero")]
    pub changed_omitted: usize,
    /// Uses outside the change that do not fit it any more.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stale_uses: Vec<StaleUses>,
    pub reached: Reach,
    /// Changed files that are not indexed, not readable as text, or changed again meanwhile.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files_not_compared: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct ChangedImpact {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<ChangeKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    pub direct_uses: usize,
    /// Direct uses outside the changed symbols, listed when the declaration changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<FileUses>,
    #[serde(skip_serializing_if = "is_zero")]
    pub uses_omitted: usize,
}

/// Everything above the changed symbols taken together.
#[derive(serde::Serialize)]
pub struct Reach {
    pub symbols: usize,
    pub files: usize,
    pub packages: Vec<String>,
    /// Entry points that can run the change, nearest first: what to run to see it.
    pub entry_points: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub entry_points_omitted: usize,
    pub tests: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub tests_omitted: usize,
    /// Changed callables that no test reaches, not even through a use by name only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reached_by_no_test: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub reached_by_no_test_omitted: usize,
    /// The walk stopped at a limit, so the counts are lower bounds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

/// `files` holds the versions around the change; the tree on disk is the state after it.
pub fn of_change(
    index: &Index,
    changed: &ChangedFiles,
    depth: Option<u32>,
    cancelled: &AtomicBool,
) -> Result<(std::sync::Arc<Snapshot>, Impact), IndexError> {
    let deadline = Instant::now() + COMPARE_LIMIT;
    let files = &changed.files;
    let mut files_not_compared = changed.unreadable.clone();
    let mut compared: Vec<(&FileVersions, Compared)> = Vec::new();
    for file in files {
        match compare(file, deadline) {
            Some(found) => compared.push((file, found)),
            None => files_not_compared.push(file.path.clone()),
        }
    }
    let snapshot = index.refresh(cancelled)?;
    let graph = &snapshot.graph;
    let before = index.before(&names_to_follow(&compared), &former(&compared), cancelled)?;
    // Left out of the index, or changed again since it was read.
    compared.retain(|(file, compared)| {
        let current = compared.is_current(graph, &file.path);
        if !current {
            files_not_compared.push(file.path.clone());
        }
        current
    });
    let stale_uses = find(&before, graph, &compared);

    let mut rows = Vec::new();
    let mut starts = Vec::new();
    for (file, compared) in &compared {
        for change in &compared.changes {
            let (version, sym) = if change.kind == ChangeKind::Removed {
                (&before, compared.former(&before, &file.path, change.local))
            } else {
                (graph, compared.current(graph, &file.path, change.local))
            };
            let Some(sym) = sym else { continue };
            // A changed type is already reported through the members that changed in it.
            let members_tell = change.kind == ChangeKind::Body
                && change.symbol_kind != SymbolKind::Constant
                && !change.symbol_kind.is_callable();
            if change.symbol_kind == SymbolKind::Module || members_tell {
                continue;
            }
            if change.kind != ChangeKind::Removed {
                starts.push(sym);
            }
            rows.push((version, sym, change));
        }
    }
    let changed_symbols: HashSet<Sym> = starts.iter().copied().collect();
    let changed_omitted = cap(&mut rows, CHANGED);
    let changed = rows
        .into_iter()
        .map(|(version, sym, change)| {
            let listed = matches!(change.kind, ChangeKind::Removed | ChangeKind::Declaration);
            let mut row = direct(version, sym, listed, |within| {
                std::ptr::eq(version, graph) && within.is_some_and(|within| changed_symbols.contains(&within))
            });
            row.change = Some(change.kind);
            if change.kind == ChangeKind::Declaration {
                row.before = change.before.as_ref().map(|shape| shape.declaration.clone());
            }
            row.after = change.after.as_ref().filter(|_| change.kind != ChangeKind::Body).map(|shape| shape.declaration.clone());
            row
        })
        .collect();
    let reached = reach(graph, &starts, depth);
    Ok((std::sync::Arc::clone(&snapshot), Impact { changed, changed_omitted, stale_uses, reached, files_not_compared }))
}

/// What a planned change of these symbols would reach.
pub fn of_symbols(graph: &Graph, symbols: &[String], depth: Option<u32>) -> Result<Impact, SelectError> {
    let mut starts = Vec::new();
    for text in symbols {
        starts.extend(select(graph, text, None)?);
    }
    let mut listed = starts.clone();
    let changed_omitted = cap(&mut listed, CHANGED);
    let changed = listed.into_iter().map(|sym| direct(graph, sym, true, |_| false)).collect();
    let reached = reach(graph, &starts, depth);
    Ok(Impact { changed, changed_omitted, stale_uses: Vec::new(), reached, files_not_compared: Vec::new() })
}

fn direct(graph: &Graph, sym: Sym, listed: bool, inside_change: impl Fn(Option<Sym>) -> bool) -> ChangedImpact {
    let mut uses = sites(graph, sym);
    let direct_uses = uses.len();
    let mut uses_omitted = 0;
    if listed {
        uses.retain(|site| !inside_change(site.within));
        uses.sort_by_key(|site| (site.confidence, site.role, site.file, site.line));
        uses_omitted = cap(&mut uses, USES);
    } else {
        uses.clear();
    }
    ChangedImpact {
        symbol: label(graph, sym),
        change: None,
        before: None,
        after: None,
        direct_uses,
        used_by: group(graph, &uses),
        uses_omitted,
    }
}

fn reach(graph: &Graph, starts: &[Sym], depth: Option<u32>) -> Reach {
    let limits = ReachLimits { depth: depth.unwrap_or(DEFAULT_DEPTH), symbols: REACHED };
    let reached = walk(graph, starts, limits, true, |graph, sym| users(graph, sym, false));
    let above: Vec<Sym> = reached.order.iter().copied().filter(|sym| !starts.contains(sym)).collect();
    let files: HashSet<&str> = above.iter().map(|sym| &*graph.file(*sym).path).collect();
    let packages: BTreeSet<&str> = reached
        .order
        .iter()
        .filter_map(|sym| graph.file(*sym).package)
        .map(|package| graph.packages[package as usize].name.as_str())
        .collect();
    let mut tests: Vec<String> = Vec::new();
    let mut entry_points: Vec<String> = Vec::new();
    for &sym in &reached.order {
        if graph.symbol(sym).kind.is_callable() && graph.symbol(sym).test && graph.symbol(sym).owner.is_none() {
            tests.push(label(graph, sym));
        } else if let Some(reason) = entry_reason(graph, sym) {
            entry_points.push(format!("{} ({reason})", label(graph, sym)));
        }
        for edge in module_level_uses(graph, sym) {
            let file = &graph.files[edge.file as usize];
            // The callbacks of a JavaScript test have no name, so the file stands for them.
            let (list, row) = if file.test {
                (&mut tests, file.path.to_string())
            } else {
                let line = graph.reference(edge).line;
                (&mut entry_points, format!("{}:{line} ({RUNS_ON_LOAD})", file.path))
            };
            if !list.contains(&row) {
                list.push(row);
            }
        }
    }
    let tests_omitted = cap(&mut tests, TESTS);
    let entry_points_omitted = cap(&mut entry_points, ENTRIES);
    let mut reached_by_no_test = if tests.is_empty() { Vec::new() } else { untested(graph, starts) };
    let reached_by_no_test_omitted = cap(&mut reached_by_no_test, TESTS);
    Reach {
        symbols: above.len(),
        files: files.len(),
        packages: packages.into_iter().map(str::to_owned).collect(),
        entry_points,
        entry_points_omitted,
        tests,
        tests_omitted,
        reached_by_no_test,
        reached_by_no_test_omitted,
        cut: reached.cut,
    }
}

/// One walk down from all tests answers for every changed callable.
fn untested(graph: &Graph, starts: &[Sym]) -> Vec<String> {
    let from_module_level = graph
        .incoming
        .iter()
        .filter(|edge| graph.files[edge.file as usize].test && graph.source_of(**edge).is_none())
        .map(|edge| edge.to);
    let tests: Vec<Sym> = graph.symbols().filter(|sym| graph.is_test(*sym)).chain(from_module_level).collect();
    let everything = ReachLimits { depth: u32::MAX, symbols: usize::MAX };
    let tested = walk(graph, &tests, everything, false, uses);
    starts
        .iter()
        .copied()
        .filter(|sym| graph.symbol(*sym).kind.is_callable())
        .filter(|sym| !tested.steps.contains_key(sym) && !may_have_unseen_users(graph, *sym))
        .map(|sym| label(graph, sym))
        .collect()
}