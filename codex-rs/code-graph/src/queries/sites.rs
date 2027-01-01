//! Shows symbols and the places that use them in few words.

use std::collections::BTreeMap;

use crate::facts::ReferenceKind;
use crate::graph::Confidence;
use crate::graph::Edge;
use crate::graph::Graph;
use crate::graph::Sym;

/// A symbol as `path:line`, its name and its declaration.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Declared {
    pub symbol: String,
    pub kind: crate::facts::SymbolKind,
    /// `path:first-last`, with the attributes and documentation in front of it.
    pub at: String,
    pub signature: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub doc: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

pub(super) fn declared(graph: &Graph, sym: Sym) -> Declared {
    let symbol = graph.symbol(sym);
    Declared {
        symbol: graph.qualified_name(sym),
        kind: symbol.kind,
        at: span(graph, sym),
        signature: symbol.signature.to_string(),
        doc: symbol.doc.to_string(),
        test: graph.is_test(sym),
    }
}

pub(super) fn span(graph: &Graph, sym: Sym) -> String {
    let symbol = graph.symbol(sym);
    let path = &graph.file(sym).path;
    if symbol.start_line == symbol.end_line {
        format!("{path}:{}", symbol.start_line)
    } else {
        format!("{path}:{}-{}", symbol.start_line, symbol.end_line)
    }
}

/// `name path:line`: enough to open it or to ask about it again.
pub(super) fn label(graph: &Graph, sym: Sym) -> String {
    format!("{} {}:{}", graph.short_name(sym), graph.file(sym).path, graph.symbol(sym).name_line)
}

/// How a use treats the symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Call,
    Construct,
    Implement,
    Write,
    Read,
    Type,
    Import,
}

impl Role {
    pub(super) fn of(graph: &Graph, edge: Edge) -> Self {
        match graph.reference(edge).kind {
            // `Store::open()` calls the function; for the type it is only a mention.
            ReferenceKind::Call if graph.symbol(edge.to).kind.is_type() && !names_target(graph, edge) => Self::Type,
            ReferenceKind::Call | ReferenceKind::Macro => Self::Call,
            ReferenceKind::Construct => Self::Construct,
            ReferenceKind::Implement => Self::Implement,
            ReferenceKind::Write => Self::Write,
            ReferenceKind::Value | ReferenceKind::Field
                if graph.symbol(edge.to).kind.is_type() && !names_target(graph, edge) =>
            {
                Self::Type
            }
            ReferenceKind::Value | ReferenceKind::Field => Self::Read,
            ReferenceKind::Type => Self::Type,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Construct => "construct",
            Self::Implement => "implement",
            Self::Write => "write",
            Self::Read => "read",
            Self::Type => "type",
            Self::Import => "import",
        }
    }
}

/// False for an edge that comes from the qualifier of a path.
fn names_target(graph: &Graph, edge: Edge) -> bool {
    let facts = &graph.files[edge.file as usize].facts;
    facts.name(graph.reference(edge).name) == graph.name(edge.to)
}

/// One place that uses a symbol.
#[derive(Clone, Copy)]
pub(super) struct Site {
    pub(super) file: u32,
    pub(super) line: u32,
    pub(super) role: Role,
    pub(super) within: Option<Sym>,
    pub(super) confidence: Confidence,
    /// The use names this trait or base member, which the symbol implements.
    pub(super) through: Option<Sym>,
}

pub(super) fn sites(graph: &Graph, sym: Sym) -> Vec<Site> {
    let mut sites: Vec<Site> = graph.incoming(sym).iter().map(|edge| site(graph, *edge, None)).collect();
    if let Some(base) = graph.implements(sym) {
        sites.extend(graph.incoming(base).iter().map(|edge| site(graph, *edge, Some(base))));
    }
    for &(file, line) in graph.imported_at.get(&sym).into_iter().flatten() {
        sites.push(Site {
            file,
            line,
            role: Role::Import,
            within: None,
            confidence: Confidence::Resolved,
            through: None,
        });
    }
    sites
}

pub(super) fn site(graph: &Graph, edge: Edge, through: Option<Sym>) -> Site {
    Site {
        file: edge.file,
        line: graph.reference(edge).line,
        role: Role::of(graph, edge),
        within: graph.source_of(edge),
        confidence: edge.confidence,
        through,
    }
}

/// The uses in one file, one text per enclosing symbol: `89,120 call in select_source`.
#[derive(Debug, serde::Serialize)]
pub struct FileUses {
    pub path: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
    pub uses: Vec<String>,
}

/// Group sites by file and enclosing symbol. Files come in path order, tests last.
pub(super) fn group(graph: &Graph, sites: &[Site]) -> Vec<FileUses> {
    type Row = (Option<Sym>, Role, Confidence, Option<Sym>);
    let mut files: BTreeMap<(bool, u32), BTreeMap<Row, Vec<u32>>> = BTreeMap::new();
    for site in sites {
        let test = graph.files[site.file as usize].test || site.within.is_some_and(|within| graph.is_test(within));
        let row = (site.within, site.role, site.confidence, site.through);
        files.entry((test, site.file)).or_default().entry(row).or_default().push(site.line);
    }
    files
        .into_iter()
        .map(|((test, file), rows)| {
            let mut rows: Vec<(u32, String)> = rows
                .into_iter()
                .map(|((within, role, confidence, through), mut lines)| {
                    lines.sort_unstable();
                    lines.dedup();
                    let first = lines.first().copied().unwrap_or_default();
                    (first, describe(graph, &lines, role, within, confidence, through))
                })
                .collect();
            rows.sort();
            FileUses {
                path: graph.files[file as usize].path.to_string(),
                test,
                uses: rows.into_iter().map(|(_, text)| text).collect(),
            }
        })
        .collect()
}

fn describe(
    graph: &Graph,
    lines: &[u32],
    role: Role,
    within: Option<Sym>,
    confidence: Confidence,
    through: Option<Sym>,
) -> String {
    let lines: Vec<String> = lines.iter().map(u32::to_string).collect();
    let mut text = format!("{} {}", lines.join(","), role.label());
    if let Some(within) = within {
        text.push_str(" in ");
        text.push_str(&graph.short_name(within));
    }
    if let Some(through) = through {
        text.push_str(" through ");
        text.push_str(&graph.short_name(through));
    }
    if confidence == Confidence::Candidate {
        text.push_str(" (by name only)");
    }
    text
}
