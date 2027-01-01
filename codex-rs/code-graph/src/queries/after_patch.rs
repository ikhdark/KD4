//! What a patch means for the code around it: uses that no longer fit, who uses a changed
//! declaration, and declarations that nothing uses any more.

use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use super::cap;
use super::changed_symbols::ChangeKind;
use super::changed_symbols::Compared;
use super::changed_symbols::FileVersions;
use super::changed_symbols::compare;
use super::is_zero;
use super::reach::entry_reason;
use super::sites::label;
use super::sites::sites;
use super::stale_uses::StaleUses;
use super::stale_uses::can_break;
use super::stale_uses::find;
use super::stale_uses::former;
use super::stale_uses::names_to_follow;
use super::unused::reportable;
use crate::facts::Visibility;
use crate::graph::Graph;
use crate::index::Index;
use crate::index::IndexError;

const SITES: usize = 6;

pub struct AfterPatch {
    pub stale: Vec<StaleUses>,
    pub changed: Vec<ChangedDeclaration>,
    /// `symbol path:line`.
    pub without_uses: Vec<String>,
}

/// A declaration that changed while its uses elsewhere still fit, as far as the graph can tell.
#[derive(Debug, serde::Serialize)]
pub struct ChangedDeclaration {
    pub symbol: String,
    pub now: String,
    /// Uses outside the changed files.
    pub uses: usize,
    pub sites: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

/// `files` holds the versions around one change; the tree on disk is the state after it.
pub fn after_patch(
    index: &Index,
    files: &[FileVersions],
    limit: Duration,
    cancelled: &AtomicBool,
) -> Result<AfterPatch, IndexError> {
    let deadline = Instant::now() + limit;
    let compared: Vec<(&FileVersions, Compared)> =
        files.iter().filter_map(|file| Some((file, compare(file, deadline)?))).collect();
    let all = || compared.iter().flat_map(|(_, compared)| &compared.changes);
    let mut found = AfterPatch { stale: Vec::new(), changed: Vec::new(), without_uses: Vec::new() };
    let breaks = all().any(can_break);
    // Most edits stop here, before any index work.
    if !breaks
        && !all().any(|change| change.kind == ChangeKind::Declaration)
        && compared.iter().all(|(_, compared)| compared.dropped_names.is_empty())
    {
        return Ok(found);
    }
    // The graph has only the edges of these names: what a new question follows has to be added here.
    let mut names = names_to_follow(&compared);
    names.extend(all().filter(|change| change.kind == ChangeKind::Declaration).map(|change| change.name.clone()));
    names.extend(compared.iter().flat_map(|(_, compared)| compared.dropped_names.iter().cloned()));
    let former = former(&compared);
    let (after, before) = index.around(&names, breaks.then_some(former.as_slice()), cancelled)?;
    found.stale = before.map_or_else(Vec::new, |before| find(&before, &after, &compared));
    found.changed = changed_declarations(&after, &compared, &found.stale);
    found.without_uses = without_uses(&after, &compared);
    Ok(found)
}

fn changed_declarations(
    graph: &Graph,
    compared: &[(&FileVersions, Compared)],
    stale: &[StaleUses],
) -> Vec<ChangedDeclaration> {
    let touched = |path: &str| compared.iter().any(|(file, _)| file.path == path);
    let mut rows = Vec::new();
    for (file, compared) in compared {
        for change in compared.changes.iter().filter(|change| change.kind == ChangeKind::Declaration) {
            let (Some(sym), Some(now)) = (compared.current(graph, &file.path, change.local), &change.after) else { continue };
            // A visibility alone shows in neither text, and only makes uses possible or reports itself.
            if change.before.as_ref() == Some(now) || graph.is_test(sym) {
                continue;
            }
            let symbol = label(graph, sym);
            if stale.iter().any(|stale| stale.symbol == symbol) {
                continue;
            }
            let mut places: Vec<String> = sites(graph, sym)
                .iter()
                .map(|site| (&*graph.files[site.file as usize].path, site.line))
                .filter(|(path, _)| !touched(path))
                .map(|(path, line)| format!("{path}:{line}"))
                .collect();
            places.dedup();
            if places.is_empty() {
                continue;
            }
            let uses = places.len();
            let omitted = cap(&mut places, SITES);
            rows.push(ChangedDeclaration { symbol, now: now.declaration.clone(), uses, sites: places, omitted });
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.uses));
    rows
}

/// Declarations whose name a changed file no longer uses, and that nothing else uses either.
fn without_uses(graph: &Graph, compared: &[(&FileVersions, Compared)]) -> Vec<String> {
    let dropped = |name: &str| compared.iter().any(|(_, compared)| compared.dropped_names.contains(name));
    graph
        .symbols()
        .filter(|sym| dropped(graph.name(*sym)))
        .filter(|sym| {
            reportable(graph, *sym)
                && graph.symbol(*sym).visibility != Visibility::Public
                && entry_reason(graph, *sym).is_none()
                && !graph.unlinked.contains_key(graph.name(*sym))
                && !graph.imported_at.contains_key(sym)
                && graph.incoming(*sym).iter().all(|edge| graph.source_of(*edge) == Some(*sym))
        })
        .map(|sym| label(graph, sym))
        .collect()
}