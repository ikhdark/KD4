//! Compares two versions of a file symbol by symbol.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use crate::extract::extract;
use crate::facts::Arity;
use crate::facts::FileFacts;
use crate::facts::Symbol;
use crate::facts::SymbolKind;
use crate::facts::one_line;
use crate::focus::last_segment;
use crate::graph::Graph;
use crate::graph::Sym;

/// One file before and after a change. `None` is a file that did not exist.
pub struct FileVersions {
    /// Relative to the indexed root, with `/`.
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// A change as its caller read it.
pub struct ChangedFiles {
    pub files: Vec<FileVersions>,
    /// Changed files whose text could not be read, by path.
    pub unreadable: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Removed,
    /// The declaration differs: parameters, result, visibility or bounds.
    Declaration,
    Body,
    Added,
}

pub(super) struct Change {
    pub(super) kind: ChangeKind,
    pub(super) symbol_kind: SymbolKind,
    pub(super) name: String,
    /// The type it is a member of, without its path; empty otherwise.
    pub(super) owner: String,
    /// Index into the symbols of the version that has it: the old one only when removed.
    pub(super) local: u32,
    pub(super) before: Option<Shape>,
    pub(super) after: Option<Shape>,
}

/// What a use of the symbol relies on.
#[derive(Clone, PartialEq)]
pub(super) struct Shape {
    pub(super) declaration: String,
    pub(super) arity: Option<Arity>,
}

pub(super) struct Compared {
    pub(super) old: Option<Arc<FileFacts>>,
    new_fingerprint: Option<u64>,
    pub(super) changes: Vec<Change>,
    /// Names that the old version used and the new one does not.
    pub(super) dropped_names: HashSet<String>,
}

impl Compared {
    /// The symbol behind a local number, or `None` when the graph holds another version of the file.
    pub(super) fn current(&self, graph: &Graph, path: &str, local: u32) -> Option<Sym> {
        symbol(graph, path, local, self.new_fingerprint?)
    }

    /// The same in a graph of the tree before the change.
    pub(super) fn former(&self, graph: &Graph, path: &str, local: u32) -> Option<Sym> {
        symbol(graph, path, local, self.old.as_ref()?.fingerprint)
    }

    /// Whether the graph holds the version that was compared, or rightly lacks a deleted file.
    pub(super) fn is_current(&self, graph: &Graph, path: &str) -> bool {
        let known = graph.files.binary_search_by(|file| (*file.path).cmp(path)).ok();
        known.map(|index| graph.files[index].facts.fingerprint) == self.new_fingerprint
    }
}

fn symbol(graph: &Graph, path: &str, local: u32, fingerprint: u64) -> Option<Sym> {
    let index = graph.files.binary_search_by(|file| (*file.path).cmp(path)).ok()?;
    let file = &graph.files[index];
    (file.facts.fingerprint == fingerprint).then_some(file.first_symbol + local)
}

type Key<'f> = (&'f str, &'f str, &'f str, &'f str, bool);

fn key<'f>(facts: &'f FileFacts, symbol: &Symbol) -> Key<'f> {
    let text = |id: Option<u32>| id.map_or("", |id| facts.name(id));
    let owner = text(symbol.owner);
    (facts.name(symbol.name), owner, text(symbol.implements), facts.name(symbol.module), symbol.kind.is_callable())
}

fn indexed(facts: &FileFacts) -> HashMap<Key<'_>, Vec<u32>> {
    let mut found: HashMap<Key<'_>, Vec<u32>> = HashMap::new();
    for (local, symbol) in facts.symbols.iter().enumerate() {
        found.entry(key(facts, symbol)).or_default().push(local as u32);
    }
    found
}

fn source<'s>(text: &'s str, symbol: &Symbol) -> &'s str {
    text.get(symbol.start_byte as usize..symbol.end_byte as usize).unwrap_or_default()
}

/// Git can check a file out with other line endings than it stores.
fn same_text(a: &str, b: &str) -> bool {
    let plain = |text: &'_ str| text.bytes().filter(|byte| *byte != b'\r').collect::<Vec<_>>();
    a == b || plain(a) == plain(b)
}

/// The declaration in full, since the stored signature is cut for display.
fn shape(facts: &FileFacts, text: &str, symbol: &Symbol) -> Shape {
    let value = symbol.value_type.map_or("", |value| facts.name(value));
    let declaration = if symbol.signature.ends_with('…') {
        let source = source(text, symbol);
        let end = source.find(['{', ';']).unwrap_or(source.len());
        one_line(&source[..end], usize::MAX).to_string()
    } else {
        symbol.signature.to_string()
    };
    let declaration =
        // Not every language shows the type of a field in its declaration.
        if declaration.contains(value) { declaration } else { format!("{declaration}: {value}") };
    Shape { declaration, arity: symbol.arity }
}

/// `None` when a version cannot be parsed.
pub(super) fn compare(file: &FileVersions, deadline: Instant) -> Option<Compared> {
    let parse = |text: &Option<String>| match text {
        Some(text) => extract(&file.path, text, deadline).map(Some),
        None => Some(None),
    };
    let old = parse(&file.before)?.map(Arc::new);
    let new = parse(&file.after)?;
    let empty = FileFacts::default();
    let (old_facts, new_facts) = (old.as_deref().unwrap_or(&empty), new.as_ref().unwrap_or(&empty));
    let (old_text, new_text) =
        (file.before.as_deref().unwrap_or_default(), file.after.as_deref().unwrap_or_default());
    let before = indexed(old_facts);
    let after = indexed(new_facts);
    let mut changes = Vec::new();
    for (key, olds) in &before {
        let news = after.get(key).map_or(&[][..], Vec::as_slice);
        for (position, &local) in olds.iter().enumerate() {
            let symbol = &old_facts.symbols[local as usize];
            let was = shape(old_facts, old_text, symbol);
            // Variants for different platforms share a key and keep their order.
            let Some(&matching) = news.get(position) else {
                changes.push(Change {
                    kind: ChangeKind::Removed,
                    symbol_kind: symbol.kind,
                    name: key.0.to_owned(),
                    owner: last_segment(key.1).to_owned(),
                    local,
                    before: Some(was),
                    after: None,
                });
                continue;
            };
            let now_symbol = &new_facts.symbols[matching as usize];
            let now = shape(new_facts, new_text, now_symbol);
            let kind = if was != now || symbol.visibility != now_symbol.visibility {
                ChangeKind::Declaration
            } else if !same_text(source(old_text, symbol), source(new_text, now_symbol)) {
                ChangeKind::Body
            } else {
                continue;
            };
            changes.push(Change {
                kind,
                symbol_kind: now_symbol.kind,
                name: key.0.to_owned(),
                    owner: last_segment(key.1).to_owned(),
                local: matching,
                before: Some(was),
                after: Some(now),
            });
        }
    }
    for (key, news) in &after {
        let known = before.get(key).map_or(0, Vec::len);
        for &local in news.iter().skip(known) {
            let symbol = &new_facts.symbols[local as usize];
            changes.push(Change {
                kind: ChangeKind::Added,
                symbol_kind: symbol.kind,
                name: key.0.to_owned(),
                    owner: last_segment(key.1).to_owned(),
                local,
                before: None,
                after: Some(shape(new_facts, new_text, symbol)),
            });
        }
    }
    changes.sort_by_key(|change| (change.kind, change.local));
    let used = |facts: &FileFacts| {
        facts.references.iter().map(|reference| facts.name(reference.name).to_owned()).collect::<HashSet<_>>()
    };
    let dropped_names = &used(old_facts) - &used(new_facts);
    let new_fingerprint = new.as_ref().map(|new| new.fingerprint);
    Some(Compared { old, new_fingerprint, changes, dropped_names })
}
