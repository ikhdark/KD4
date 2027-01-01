//! Finds uses elsewhere that still rely on the old shape of a changed symbol.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use codex_tool_artifacts::source::code_sections::SourceKind;
use codex_tool_artifacts::source::code_sections::source_kind;

use super::cap;
use super::changed_symbols::Change;
use super::changed_symbols::ChangeKind;
use super::changed_symbols::Compared;
use super::changed_symbols::FileVersions;
use super::changed_symbols::compare;
use super::is_zero;
use crate::facts::FileFacts;
use crate::facts::Import;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::graph::Confidence;
use crate::graph::Edge;
use crate::graph::Graph;
use crate::graph::Sym;
use crate::index::Former;
use crate::index::Index;
use crate::index::IndexError;

/// Short enough for a patch receipt; `omitted` counts the rest.
const SITES: usize = 10;

/// One changed symbol and the places that do not fit it any more.
#[derive(Debug, serde::Serialize)]
pub struct StaleUses {
    pub symbol: String,
    pub reason: StaleReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
    /// `path:line in enclosing symbol`.
    pub sites: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    /// The name is gone and nothing took its place.
    Removed,
    /// The call passes a number of arguments that the callable does not take, or the
    /// callable is passed on by name to code that expects the old number.
    ArgumentCount,
    /// The value is built without a field that was added.
    MissingField,
}

/// Whether the change can break a use at all. Most edits stop here, before any index work.
fn can_break(change: &Change) -> bool {
    match change.kind {
        ChangeKind::Removed => true,
        ChangeKind::Declaration => {
            let arity = |shape: &Option<super::changed_symbols::Shape>| shape.as_ref().and_then(|shape| shape.arity);
            arity(&change.before) != arity(&change.after)
        }
        ChangeKind::Added => change.symbol_kind == SymbolKind::Field,
        ChangeKind::Body => false,
    }
}

/// `files` holds the versions around one change; the tree on disk is the state after it.
pub fn stale_uses(
    index: &Index,
    files: &[FileVersions],
    limit: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<StaleUses>, IndexError> {
    let deadline = Instant::now() + limit;
    let compared: Vec<(&FileVersions, Compared)> =
        files.iter().filter_map(|file| Some((file, compare(file, deadline)?))).collect();
    if !compared.iter().flat_map(|(_, compared)| &compared.changes).any(can_break) {
        return Ok(Vec::new());
    }
    let (after, before) = index.around(&names_to_follow(&compared), Some(&former(&compared)), cancelled)?;
    Ok(before.map_or_else(Vec::new, |before| find(&before, &after, &compared)))
}

/// The names whose uses decide the answer. Literals of a struct are found by its own name.
pub(super) fn names_to_follow(compared: &[(&FileVersions, Compared)]) -> HashSet<String> {
    compared
        .iter()
        .flat_map(|(_, compared)| &compared.changes)
        .filter(|change| can_break(change))
        .map(|change| if change.kind == ChangeKind::Added { change.owner.clone() } else { change.name.clone() })
        .collect()
}

pub(super) fn former<'f>(compared: &'f [(&FileVersions, Compared)]) -> Vec<Former<'f>> {
    compared.iter().map(|(file, compared)| (file.path.as_str(), compared.old.clone())).collect()
}

pub(super) fn find(before: &Graph, after: &Graph, compared: &[(&FileVersions, Compared)]) -> Vec<StaleUses> {
    let linked = Linked::new(after);
    let touched: HashSet<&str> = compared.iter().map(|(file, _)| file.path.as_str()).collect();
    let mut found = Vec::new();
    for (file, compared) in compared {
        for change in compared.changes.iter().filter(|change| can_break(change)) {
            let stale = match change.kind {
                ChangeKind::Removed => compared
                    .former(before, &file.path, change.local)
                    .and_then(|sym| removed(before, after, sym, change, &linked)),
                ChangeKind::Declaration => compared
                    .current(after, &file.path, change.local)
                    .and_then(|sym| argument_count(after, sym, change, &touched)),
                ChangeKind::Added => missing_field(after, &file.path, change, compared),
                ChangeKind::Body => None,
            };
            found.extend(stale);
        }
    }
    found
}

/// Uses and imports that still lead to a symbol.
struct Linked<'g> {
    uses: HashSet<(u32, u32)>,
    imports: HashSet<(u32, u32, &'g str)>,
}

impl<'g> Linked<'g> {
    fn new(graph: &'g Graph) -> Self {
        // `Status::Gone` still finds `Status`; only an edge for the last name counts.
        let names_target = |edge: &&Edge| {
            let reference = graph.reference(**edge);
            let Some(qualifier) = reference.qualifier else { return true };
            let facts = &graph.files[edge.file as usize].facts;
            let target = graph.name(edge.to);
            // The target can have another name than the use, after `use old as new`.
            facts.name(reference.name) == target || facts.name(qualifier).rsplit(['.', ':']).next() != Some(target)
        };
        let uses = graph.incoming.iter().filter(names_target).map(|edge| (edge.file, edge.reference)).collect();
        let imports = graph
            .imported_at
            .iter()
            .flat_map(|(sym, places)| places.iter().map(|(file, line)| (*file, *line, graph.name(*sym))))
            .collect();
        Self { uses, imports }
    }
}

/// Uses that meant the symbol before the change, still stand there, and mean nothing now.
fn removed(
    before: &Graph,
    after: &Graph,
    sym: Sym,
    change: &Change,
    linked: &Linked<'_>,
) -> Option<StaleUses> {
    let mut sites = BTreeMap::new();
    let mut former: BTreeMap<u32, Vec<&Reference>> = BTreeMap::new();
    for edge in before.incoming(sym).iter().filter(|edge| edge.confidence == Confidence::Resolved) {
        former.entry(edge.file).or_default().push(before.reference(*edge));
    }
    for (old_index, uses) in former {
        let old_file = &before.files[old_index as usize];
        let Ok(index) = after.files.binary_search_by(|file| file.path.cmp(&old_file.path)) else { continue };
        let file = &after.files[index];
        let untouched = file.facts.fingerprint == old_file.facts.fingerprint;
        let replaced = !untouched && has_new_origin(&old_file.facts, &file.facts, &change.name);
        let stands_for_one_of_them = |reference: &Reference| {
            uses.iter().any(|old| {
                let same_shape =
                    reference.receiver.is_some() == old.receiver.is_some() && same_role(reference.kind, old.kind);
                // In an edited file the same name can belong to another type by now.
                let same_value = || {
                    let now = spelling(&file.facts, reference);
                    now.is_some() && now == spelling(&old_file.facts, old)
                };
                same_shape && (untouched || same_value())
            })
        };
        for (position, reference) in file.facts.references.iter().enumerate() {
            if file.facts.name(reference.name) == change.name
                && !linked.uses.contains(&(index as u32, position as u32))
                && (reference.receiver.is_some() || !replaced)
                && stands_for_one_of_them(reference)
            {
                sites.insert((index as u32, reference.line), reference.scope.map(|scope| file.first_symbol + scope));
            }
        }
    }
    for &(file, line) in before.imported_at.get(&sym).into_iter().flatten() {
        let old_file = &before.files[file as usize];
        let Ok(index) = after.files.binary_search_by(|file| file.path.cmp(&old_file.path)) else { continue };
        let still_resolves = linked.imports.contains(&(index as u32, line, change.name.as_str()));
        let file = &after.files[index];
        if has_new_origin(&old_file.facts, &file.facts, &change.name) {
            continue;
        }
        let still_there = file.facts.imports.iter().any(|import| {
            import.line == line
                && (file.facts.name(import.source).rsplit(['.', ':']).next() == Some(change.name.as_str())
                    || import.item.is_some_and(|item| file.facts.name(item) == change.name))
        });
        if still_there && !still_resolves {
            sites.insert((index as u32, line), None);
        }
    }
    report(after, before.qualified_name(sym), StaleReason::Removed, None, sites)
}

/// Whether an edit now imports the name from somewhere else, such as a library in place of
/// a declaration of this tree. A new glob import can bring in any name.
fn has_new_origin(old: &FileFacts, new: &FileFacts, name: &str) -> bool {
    let origins = |facts: &FileFacts| -> HashSet<(bool, String)> {
        let brings = |import: &&Import| import.glob || facts.name(import.alias) == name;
        facts
            .imports
            .iter()
            .filter(brings)
            .map(|import| (import.glob, facts.name(import.source).to_owned()))
            .collect()
    };
    !origins(new).is_subset(&origins(old))
}

/// What stands in front of the name, as far as the file tells. `None` when a part is unknown.
fn spelling(facts: &FileFacts, reference: &Reference) -> Option<String> {
    let mut text = reference.qualifier.map_or(String::new(), |qualifier| facts.name(qualifier).to_owned());
    let mut next = reference.receiver;
    while let Some(id) = next {
        let (part, base) = match facts.expressions[id as usize] {
            TypeExpr::Written(name) if facts.name(name).is_empty() => return None,
            TypeExpr::Written(name) | TypeExpr::Named(name) => (facts.name(name), None),
            TypeExpr::Call(name) => (facts.name(name), None),
            TypeExpr::Owner => ("self", None),
            TypeExpr::Field(base, name) | TypeExpr::Method(base, name) => (facts.name(name), Some(base)),
        };
        text.push('.');
        text.push_str(part);
        next = base;
    }
    Some(text)
}

fn same_role(a: ReferenceKind, b: ReferenceKind) -> bool {
    let member = |kind| matches!(kind, ReferenceKind::Field | ReferenceKind::Write);
    a == b || (member(a) && member(b))
}

fn argument_count(after: &Graph, sym: Sym, change: &Change, touched: &HashSet<&str>) -> Option<StaleUses> {
    // JavaScript accepts any number of arguments, so a different one proves nothing.
    if matches!(source_kind(&after.file(sym).path), Some(SourceKind::JavaScript)) {
        return None;
    }
    let old_minimum = change.before.as_ref()?.arity?.min;
    let arity = after.symbol(sym).arity?;
    let takes_receiver = after.symbol(sym).takes_receiver;
    let base = after.implements(sym).map_or(&[][..], |base| after.incoming(base));
    let mut sites = BTreeMap::new();
    for edge in after.incoming(sym).iter().chain(base) {
        let reference = after.reference(*edge);
        if edge.confidence != Confidence::Resolved {
            continue;
        }
        if reference.kind == ReferenceKind::Value {
            // `.map(convert)`: whoever receives the function calls it with the old number,
            // unless that code is part of the change.
            let path = &*after.files[edge.file as usize].path;
            if !arity.accepts(old_minimum) && !touched.contains(path) {
                sites.insert((edge.file, reference.line), after.source_of(*edge));
            }
            continue;
        }
        let Some(count) = reference.arguments.filter(|_| reference.kind == ReferenceKind::Call) else { continue };
        // `Type::method(value, ..)` passes the receiver as its first argument.
        let through_type = takes_receiver && reference.receiver.is_none();
        let count = if through_type { count.saturating_sub(1) } else { count };
        if !arity.accepts(count) {
            sites.insert((edge.file, reference.line), after.source_of(*edge));
        }
    }
    let now = change.after.as_ref().map(|shape| shape.declaration.clone());
    report(after, after.qualified_name(sym), StaleReason::ArgumentCount, now, sites)
}

/// Rust struct literals must name every field unless they end in `..base`.
fn missing_field(after: &Graph, path: &str, change: &Change, compared: &Compared) -> Option<StaleUses> {
    if !path.ends_with(".rs") {
        return None;
    }
    let field = compared.current(after, path, change.local)?;
    let owner = after.owner_type.get(&field).copied()?;
    // A new struct has no old literals, and tuple structs are built by a call.
    let owner_name = after.name(owner);
    let old = compared.old.as_ref()?;
    let existed = old.symbols.iter().any(|symbol| {
        old.name(symbol.name) == owner_name && matches!(symbol.kind, SymbolKind::Struct | SymbolKind::Variant)
    });
    let fields = after.members(owner).iter().filter(|member| after.symbol(**member).kind == SymbolKind::Field).count();
    if !existed || change.name.starts_with(|ch: char| ch.is_ascii_digit()) {
        return None;
    }
    let mut sites = BTreeMap::new();
    for edge in after.incoming(owner) {
        let reference = after.reference(*edge);
        // The count is absent for literals with a base value.
        if reference.kind == ReferenceKind::Construct
            && after.files[edge.file as usize].facts.name(reference.name) == owner_name
            && reference.arguments.is_some_and(|count| (count as usize) < fields)
        {
            sites.insert((edge.file, reference.line), after.source_of(*edge));
        }
    }
    let now = change.after.as_ref().map(|shape| shape.declaration.clone());
    report(after, after.qualified_name(field), StaleReason::MissingField, now, sites)
}

fn report(
    graph: &Graph,
    symbol: String,
    reason: StaleReason,
    now: Option<String>,
    sites: BTreeMap<(u32, u32), Option<Sym>>,
) -> Option<StaleUses> {
    let mut sites: Vec<String> = sites
        .into_iter()
        .map(|((file, line), within)| {
            let path = &graph.files[file as usize].path;
            match within {
                Some(within) => format!("{path}:{line} in {}", graph.short_name(within)),
                None => format!("{path}:{line}"),
            }
        })
        .collect();
    if sites.is_empty() {
        return None;
    }
    let omitted = cap(&mut sites, SITES);
    Some(StaleUses { symbol, reason, now, sites, omitted })
}
