//! What files and folders declare, and which symbols fit a description.

use super::cap;
use super::is_zero;
use super::select::SelectError;
use super::select::in_path;
use super::sites::Declared;
use super::sites::declared;
use crate::facts::SymbolKind;
use crate::facts::Visibility;
use crate::graph::Graph;
use crate::graph::Sym;
use crate::index::Snapshot;

const DEFAULT_ROWS: usize = 400;
const DEFAULT_MATCHES: usize = 20;

pub struct Request<'a> {
    /// Files or folders; empty for the whole tree, which then needs a query.
    pub paths: &'a [String],
    /// What the wanted code does, in plain words.
    pub query: Option<&'a str>,
    /// Leave out what only its own module can use.
    pub exported_only: bool,
    pub tests: bool,
    pub limit: Option<usize>,
}

#[derive(serde::Serialize)]
pub struct Outline {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileOutline>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<Match>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

#[derive(serde::Serialize)]
pub struct FileOutline {
    pub path: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub module: String,
    pub lines: u32,
    /// `first-last declaration`; members follow their type, indented.
    pub symbols: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

#[derive(serde::Serialize)]
pub struct Match {
    #[serde(flatten)]
    pub declared: Declared,
    pub uses: usize,
    /// Share of the words asked for that occur in or around the symbol.
    pub covers: f32,
}

pub fn outline(snapshot: &Snapshot, request: &Request<'_>) -> Result<Outline, SelectError> {
    let graph = &snapshot.graph;
    for path in request.paths {
        let path = path.replace('\\', "/");
        if !graph.files.iter().any(|file| in_path(&file.path, &path)) {
            return Err(SelectError::UnknownPath { path });
        }
    }
    let within = |path: &str| {
        request.paths.is_empty() || request.paths.iter().any(|wanted| in_path(path, &wanted.replace('\\', "/")))
    };
    Ok(match request.query {
        Some(query) => matches(snapshot, query, request, within),
        None => files(graph, request, within),
    })
}

fn matches(snapshot: &Snapshot, query: &str, request: &Request<'_>, within: impl Fn(&str) -> bool) -> Outline {
    let graph = &snapshot.graph;
    let mut ranked = snapshot.search().rank(graph, query);
    ranked.retain(|(sym, _, _)| {
        within(&graph.file(*sym).path)
            && (request.tests || !graph.is_test(*sym))
            && (!request.exported_only || graph.symbol(*sym).visibility != Visibility::Private)
    });
    // Far below the best score the words only match by accident.
    let floor = ranked.first().map_or(0.0, |(_, score, _)| score * 0.35);
    ranked.retain(|(_, score, _)| *score >= floor);
    let omitted = cap(&mut ranked, request.limit.unwrap_or(DEFAULT_MATCHES));
    let matches = ranked
        .into_iter()
        .map(|(sym, _, covered)| Match {
            declared: declared(graph, sym),
            uses: graph.incoming(sym).len(),
            covers: (covered * 100.0).round() / 100.0,
        })
        .collect();
    Outline { files: Vec::new(), matches, omitted }
}

fn files(graph: &Graph, request: &Request<'_>, within: impl Fn(&str) -> bool) -> Outline {
    let mut room = request.limit.unwrap_or(DEFAULT_ROWS);
    let mut omitted = 0;
    let mut files = Vec::new();
    for file in graph.files.iter().filter(|file| within(&file.path)) {
        if file.test && !request.tests && request.paths.iter().all(|path| *path != *file.path) {
            continue;
        }
        let mut rows: Vec<Sym> = graph.symbols_of(file).filter(|sym| listed(graph, *sym, request)).collect();
        // Members stand below their type even when an `impl` block comes later.
        rows.sort_by_key(|sym| {
            let symbol = graph.symbol(*sym);
            let owner = graph
                .owner_type
                .get(sym)
                .copied()
                .filter(|owner| graph.file(*owner).path == file.path)
                .map_or(symbol.start_line, |owner| graph.symbol(owner).start_line);
            (owner, symbol.owner.is_some(), symbol.start_line)
        });
        if rows.is_empty() {
            continue;
        }
        let left_out = cap(&mut rows, room);
        room -= rows.len();
        omitted += left_out;
        // Once the room is used up, a count of what follows is enough.
        if rows.is_empty() {
            continue;
        }
        files.push(FileOutline {
            path: file.path.to_string(),
            module: file.module.to_string(),
            lines: file.facts.lines,
            symbols: rows.into_iter().map(|sym| row(graph, sym)).collect(),
            omitted: left_out,
        });
    }
    Outline { files, matches: Vec::new(), omitted }
}

fn listed(graph: &Graph, sym: Sym, request: &Request<'_>) -> bool {
    let file = graph.file(sym);
    let symbol = graph.symbol(sym);
    let inside_function = symbol
        .parent
        .is_some_and(|parent| file.facts.symbols[parent as usize].kind.is_callable());
    !inside_function
        && symbol.kind != SymbolKind::Module
        && (request.tests || !symbol.test)
        && (!request.exported_only || symbol.visibility != Visibility::Private)
        // A field of a struct variant says little without the variant's other fields.
        && !(symbol.kind == SymbolKind::Field && file.facts.name(symbol.name).starts_with(|ch: char| ch.is_ascii_digit()))
}

fn row(graph: &Graph, sym: Sym) -> String {
    let symbol = graph.symbol(sym);
    let indent = if symbol.owner.is_some() { "  " } else { "" };
    let owner = match symbol.implements {
        // The declaration alone does not show which trait asks for the method.
        Some(implements) => format!(" [{}]", graph.file(sym).facts.name(implements)),
        None => String::new(),
    };
    let lines = if symbol.start_line == symbol.end_line {
        symbol.start_line.to_string()
    } else {
        format!("{}-{}", symbol.start_line, symbol.end_line)
    };
    format!("{indent}{lines} {}{owner}", symbol.signature)
}
