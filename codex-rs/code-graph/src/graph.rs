//! The linked graph of a source tree: files, symbols and the edges between them.

use std::collections::HashMap;
use std::sync::Arc;

use codex_tool_artifacts::source::code_sections::SourceKind;

use crate::facts::FileFacts;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::Symbol;
use crate::facts::SymbolKind;
use crate::packages::Package;

/// Index of a symbol across all files of a graph.
pub type Sym = u32;

/// Languages whose names can refer to each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Family {
    Rust,
    JavaScript,
    Python,
    PowerShell,
}

impl Family {
    pub(crate) fn of(language: SourceKind) -> Self {
        match language {
            SourceKind::Rust => Self::Rust,
            SourceKind::Python => Self::Python,
            SourceKind::PowerShell => Self::PowerShell,
            SourceKind::JavaScript | SourceKind::TypeScript | SourceKind::Tsx => Self::JavaScript,
        }
    }
}

pub struct File {
    /// Relative to the indexed root, with `/`.
    pub path: Box<str>,
    pub facts: Arc<FileFacts>,
    pub(crate) family: Family,
    /// Index into `Graph::packages`.
    pub package: Option<u32>,
    /// The file itself holds only tests, by location or by its module declaration.
    pub test: bool,
    /// The module path other code uses for it, such as `codex_core::tools::runs`.
    pub module: Box<str>,
    pub(crate) first_symbol: Sym,
}

/// How sure the link between a reference and a symbol is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// Followed through scopes, imports and written types.
    Resolved,
    /// The name matches, but the type of the receiver is unknown.
    Candidate,
}

#[derive(Clone, Copy, Debug)]
pub struct Edge {
    pub file: u32,
    /// Index into the references of that file.
    pub reference: u32,
    pub to: Sym,
    pub confidence: Confidence,
}

/// How many references found their target.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct LinkTotals {
    pub resolved: usize,
    pub candidate: usize,
    /// The name exists in the tree, but nothing ties this use to one of its symbols.
    pub unlinked: usize,
    /// No symbol of the tree has this name.
    pub external: usize,
}

pub struct Graph {
    pub files: Vec<File>,
    pub packages: Vec<Package>,
    pub totals: LinkTotals,
    pub(crate) by_name: HashMap<Box<str>, Vec<Sym>>,
    /// The file of each symbol.
    pub(crate) file_of: Vec<u32>,
    /// Edges sorted by target, then by position; `incoming_start` delimits each target.
    pub(crate) incoming: Vec<Edge>,
    pub(crate) incoming_start: Vec<u32>,
    /// Edges sorted by the symbol that holds the reference.
    pub(crate) outgoing: Vec<Edge>,
    pub(crate) outgoing_start: Vec<u32>,
    /// The trait or base member that a member implements.
    pub(crate) overrides: HashMap<Sym, Sym>,
    pub(crate) overridden_by: HashMap<Sym, Vec<Sym>>,
    /// The type a member belongs to.
    pub(crate) owner_type: HashMap<Sym, Sym>,
    pub(crate) members: HashMap<Sym, Vec<Sym>>,
    /// Uses of a name that could not be tied to one symbol, by name.
    pub(crate) unlinked: HashMap<Box<str>, Vec<(u32, u32)>>,
    /// Members of a trait or base class from outside the tree, which callers there can run.
    pub(crate) external_contract: std::collections::HashSet<Sym>,
    /// Imports that bring in a symbol: file and line.
    pub(crate) imported_at: HashMap<Sym, Vec<(u32, u32)>>,
}

impl Graph {
    pub fn symbol(&self, sym: Sym) -> &Symbol {
        let file = self.file(sym);
        &file.facts.symbols[(sym - file.first_symbol) as usize]
    }

    pub fn file(&self, sym: Sym) -> &File {
        &self.files[self.file_of[sym as usize] as usize]
    }

    pub fn symbols(&self) -> std::ops::Range<Sym> {
        0..self.file_of.len() as Sym
    }

    pub fn symbols_of(&self, file: &File) -> std::ops::Range<Sym> {
        file.first_symbol..file.first_symbol + file.facts.symbols.len() as Sym
    }

    pub fn name(&self, sym: Sym) -> &str {
        self.file(sym).facts.name(self.symbol(sym).name)
    }

    pub fn reference(&self, edge: Edge) -> &Reference {
        &self.files[edge.file as usize].facts.references[edge.reference as usize]
    }

    /// The symbol whose body holds the reference; `None` at module level.
    pub fn source_of(&self, edge: Edge) -> Option<Sym> {
        let scope = self.reference(edge).scope?;
        Some(self.files[edge.file as usize].first_symbol + scope)
    }

    pub fn incoming(&self, sym: Sym) -> &[Edge] {
        slice(&self.incoming, &self.incoming_start, sym)
    }

    pub fn outgoing(&self, sym: Sym) -> &[Edge] {
        slice(&self.outgoing, &self.outgoing_start, sym)
    }

    /// Whether the symbol exists only for tests.
    pub fn is_test(&self, sym: Sym) -> bool {
        self.symbol(sym).test || self.file(sym).test
    }

    /// `Owner::name` for members, otherwise the bare name.
    pub fn short_name(&self, sym: Sym) -> String {
        let file = self.file(sym);
        let symbol = self.symbol(sym);
        let separator = if file.family == Family::Rust { "::" } else { "." };
        let name = file.facts.name(symbol.name);
        match symbol.owner {
            Some(owner) => {
                let owner = file.facts.name(owner);
                let owner = owner.rsplit(separator).next().unwrap_or(owner);
                format!("{owner}{separator}{name}")
            }
            None => name.to_owned(),
        }
    }

    /// The name with its module, which identifies the symbol in this graph in most cases.
    pub fn qualified_name(&self, sym: Sym) -> String {
        let file = self.file(sym);
        let short = self.short_name(sym);
        let separator = if file.family == Family::Rust { "::" } else { "." };
        let inline = file.facts.name(self.symbol(sym).module);
        let mut name = file.module.to_string();
        for part in [inline, &short] {
            if !part.is_empty() {
                if !name.is_empty() {
                    name.push_str(separator);
                }
                name.push_str(part);
            }
        }
        name
    }

    /// Symbols that a call of `sym` can run besides its own body: the implementations
    /// of a trait or base member.
    pub fn implementations(&self, sym: Sym) -> &[Sym] {
        self.overridden_by.get(&sym).map_or(&[], Vec::as_slice)
    }

    pub fn implements(&self, sym: Sym) -> Option<Sym> {
        self.overrides.get(&sym).copied()
    }

    pub fn members(&self, sym: Sym) -> &[Sym] {
        self.members.get(&sym).map_or(&[], Vec::as_slice)
    }

    /// Callables and macros that some reference runs, or types it builds.
    pub(crate) fn runs(kind: ReferenceKind, target: SymbolKind) -> bool {
        match kind {
            ReferenceKind::Call | ReferenceKind::Macro | ReferenceKind::Construct => true,
            // A function passed as a value is called by whoever receives it.
            ReferenceKind::Value => target.is_callable(),
            ReferenceKind::Type | ReferenceKind::Implement | ReferenceKind::Field | ReferenceKind::Write => false,
        }
    }
}

fn slice<'a>(edges: &'a [Edge], starts: &[u32], sym: Sym) -> &'a [Edge] {
    let start = starts[sym as usize] as usize;
    let end = starts[sym as usize + 1] as usize;
    &edges[start..end]
}
