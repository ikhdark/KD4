//! Finds the symbols that a caller's text names.

use crate::graph::Graph;
use crate::graph::Sym;
use crate::scopes::segments;

/// Names offered when nothing matched.
const SUGGESTIONS: usize = 8;

#[derive(Debug, Clone)]
pub enum SelectError {
    NotFound { text: String, similar: Vec<String>, external_uses: usize },
    NoSymbolAtLine { path: String, line: u32 },
    UnknownPath { path: String },
}

impl std::fmt::Display for SelectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { text, similar, external_uses } => {
                write!(formatter, "no symbol named `{text}` is declared in the indexed source")?;
                if *external_uses > 0 {
                    write!(formatter, "; {external_uses} uses of that name could not be tied to a declaration, so it may come from a macro or a dependency: search_files finds them")?;
                }
                if !similar.is_empty() {
                    write!(formatter, "; similar names: {}", similar.join(", "))?;
                }
                Ok(())
            }
            Self::NoSymbolAtLine { path, line } => {
                write!(formatter, "no symbol covers line {line} of {path}")
            }
            Self::UnknownPath { path } => write!(
                formatter,
                "{path} is not in the index; give a path relative to the repository root of a Rust, TypeScript, JavaScript, Python or PowerShell file or folder"
            ),
        }
    }
}

/// `text` is a name, a qualified suffix such as `Store::open` or `store::Store`, or `file:line`.
pub(super) fn select(graph: &Graph, text: &str, path: Option<&str>) -> Result<Vec<Sym>, SelectError> {
    let text = text.trim().trim_end_matches("()").trim_end_matches('!');
    if let Some((file, line)) = position(text) {
        let index = file_index(graph, file).ok_or_else(|| SelectError::UnknownPath { path: file.to_owned() })?;
        return at_line(graph, index, line)
            .map(|sym| vec![sym])
            .ok_or_else(|| SelectError::NoSymbolAtLine { path: graph.files[index as usize].path.to_string(), line });
    }
    let parts = segments(text);
    let Some((&name, qualifier)) = parts.split_last() else {
        return Err(SelectError::NotFound { text: text.to_owned(), similar: Vec::new(), external_uses: 0 });
    };
    let within = path.map(|path| path.replace('\\', "/"));
    let mut found: Vec<Sym> = graph
        .by_name
        .get(name)
        .into_iter()
        .flatten()
        .copied()
        .filter(|sym| qualifier.is_empty() || ends_with(graph, *sym, qualifier, name))
        .filter(|sym| within.as_deref().is_none_or(|within| in_path(&graph.file(*sym).path, within)))
        .collect();
    if found.is_empty() {
        let external_uses = graph.unlinked.get(name).map_or(0, Vec::len);
        return Err(SelectError::NotFound { text: text.to_owned(), similar: similar(graph, name), external_uses });
    }
    // A reader who names `Store` means the type before a field or variant of the same name.
    found.sort_by_key(|sym| {
        let symbol = graph.symbol(*sym);
        (graph.is_test(*sym), symbol.owner.is_some() && !symbol.kind.is_callable(), *sym)
    });
    Ok(found)
}

/// `path.rs:120`, or `path.rs:120-140` for the symbol at its first line.
fn position(text: &str) -> Option<(&str, u32)> {
    let (file, line) = text.rsplit_once(':')?;
    let line = line.split('-').next()?.parse().ok()?;
    (file.contains('.') && !file.ends_with(':')).then_some((file, line))
}

/// Whether the file is the path or lies below it.
pub fn in_path(file: &str, path: &str) -> bool {
    let path = path.trim_start_matches("./").trim_end_matches('/');
    path.is_empty() || path == "." || file == path || file.strip_prefix(path).is_some_and(|rest| rest.starts_with('/'))
}

/// A file by its path, or by a suffix of it when only one file ends that way.
pub(super) fn file_index(graph: &Graph, path: &str) -> Option<u32> {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches("./");
    if let Ok(index) = graph.files.binary_search_by(|file| (*file.path).cmp(path)) {
        return Some(index as u32);
    }
    let mut ending = graph
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.path.strip_suffix(path).is_some_and(|rest| rest.ends_with('/')));
    let first = ending.next()?;
    ending.next().is_none().then_some(first.0 as u32)
}

/// The innermost symbol whose source covers the line.
pub(super) fn at_line(graph: &Graph, file: u32, line: u32) -> Option<Sym> {
    let file = &graph.files[file as usize];
    let covering = file
        .facts
        .symbols
        .iter()
        .enumerate()
        .filter(|(_, symbol)| symbol.start_line <= line && line <= symbol.end_line);
    covering
        .min_by_key(|(_, symbol)| symbol.end_line - symbol.start_line)
        .map(|(local, _)| file.first_symbol + local as Sym)
}

fn ends_with(graph: &Graph, sym: Sym, qualifier: &[&str], name: &str) -> bool {
    let file = graph.file(sym);
    let symbol = graph.symbol(sym);
    let owner = symbol.owner.map_or("", |owner| file.facts.name(owner));
    let inline = file.facts.name(symbol.module);
    let mut full: Vec<&str> = [&*file.module, inline, owner].into_iter().flat_map(segments).collect();
    full.push(name);
    let wanted = qualifier.len() + 1;
    let suffix = full.len() >= wanted && full[full.len() - wanted..full.len() - 1] == *qualifier;
    // `Trait::method` also names the implementations.
    let implemented = symbol.implements.map(|implemented| segments(file.facts.name(implemented)));
    suffix || (qualifier.len() == 1 && implemented.is_some_and(|parts| parts.last() == qualifier.last()))
}

/// Names that share most of their letters or words with the one asked for.
fn similar(graph: &Graph, name: &str) -> Vec<String> {
    let wanted = name.to_lowercase();
    if wanted.len() < 3 {
        return Vec::new();
    }
    let words = words(&wanted);
    let mut scored: Vec<(i32, &str)> = graph
        .by_name
        .keys()
        .filter_map(|known| {
            let lower = known.to_lowercase();
            let score = if lower == wanted {
                100
            } else if lower.contains(&wanted) || (wanted.contains(&lower) && lower.len() > 3) {
                60 - (lower.len() as i32 - wanted.len() as i32).abs().min(40)
            } else {
                let other = self::words(&lower);
                let shared = words.iter().filter(|word| other.contains(word)).count();
                if shared * 2 <= words.len().max(other.len()) {
                    return None;
                }
                30 * shared as i32 / words.len().max(other.len()) as i32
            };
            Some((score, &**known))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    scored.truncate(SUGGESTIONS);
    scored.into_iter().map(|(_, name)| name.to_owned()).collect()
}

fn words(name: &str) -> Vec<&str> {
    name.split(['_', '-']).filter(|word| word.len() > 1).collect()
}
