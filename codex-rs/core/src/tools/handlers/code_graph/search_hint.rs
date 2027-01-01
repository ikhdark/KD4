//! Owns what a text search for a name says beside its hits: where the name is declared and how much
//! it is used.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_code_graph::index::index_for;
use codex_code_graph::queries::usages;

use super::on_worker;

/// How long the hits of a search wait for the declarations.
pub(crate) const WAIT: Duration = Duration::from_millis(300);
/// How long the lookup goes on behind the search. The first index of a checkout takes a while, and
/// the next search finds it ready.
const TIME: Duration = Duration::from_secs(20);
const MAX_NAMES: usize = 4;
const MAX_DECLARATIONS: usize = 4;
const MAX_BYTES: usize = 1_200;
const DECLARING_WORDS: [&str; 17] = [
    "fn", "struct", "enum", "trait", "impl", "type", "const", "static", "mod", "let", "var", "class", "function",
    "def", "interface", "pub", "async",
];
const MORE: &str = "inspect_code usages lists the uses.";

/// The names that a pattern looks for: identifiers alone, as alternatives, or after the word that
/// declares them. Nothing for any other text.
fn names(pattern: &str) -> Vec<String> {
    let plain = pattern.replace("\\b", "").replace("\\s+", " ").replace("\\s*", " ").replace("\\s", " ").replace("\\(", "");
    let plain = plain.trim_matches(|ch| matches!(ch, '^' | '$' | '(' | ')' | ' '));
    let mut names = Vec::new();
    for alternative in plain.split('|') {
        let words = alternative.split([' ', '(', ')', '<']).filter(|word| !word.is_empty()).collect::<Vec<_>>();
        let Some((name, declaring)) = words.split_last() else { return Vec::new() };
        let identifier = name.len() >= 3
            && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            && !name.starts_with(|ch: char| ch.is_ascii_digit());
        // A plain word such as `error` is more often searched as text than as a name.
        let looks_like_code = !declaring.is_empty() || name.contains('_') || name.chars().skip(1).any(|ch| ch.is_ascii_uppercase());
        if !identifier || !looks_like_code || !declaring.iter().all(|word| DECLARING_WORDS.contains(word)) {
            return Vec::new();
        }
        names.push((*name).to_owned());
    }
    names.sort_unstable();
    names.dedup();
    if names.len() > MAX_NAMES { Vec::new() } else { names }
}

fn describe(found: &usages::Usages) -> Vec<String> {
    let mut rows = found.symbols.iter().take(MAX_DECLARATIONS).map(|symbol| {
        let uses = symbol.counts.values().sum::<usize>();
        format!("{} at {}: {uses} uses", symbol.declared.signature, symbol.declared.at)
    }).collect::<Vec<_>>();
    if found.same_name_uses_not_linked > 0 && !rows.is_empty() {
        rows.push(format!("{} more uses of the name {} could not be told apart", found.same_name_uses_not_linked, found.query));
    }
    let more = found.symbols.len().saturating_sub(MAX_DECLARATIONS) + found.also_declared.len() + found.also_declared_omitted;
    if more > 0 && !rows.is_empty() {
        rows.push(format!("{more} more declarations of {}", found.query));
    }
    rows
}

/// None when the pattern is no name or nothing declares it.
pub(crate) async fn declarations(patterns: Vec<String>, searched: PathBuf) -> Option<String> {
    let [pattern] = patterns.as_slice() else { return None };
    let names = names(pattern);
    if names.is_empty() {
        return None;
    }
    let folder = if searched.is_file() { searched.parent().map(Path::to_path_buf)? } else { searched };
    let root = codex_git_utils::get_git_repo_root(&folder)?;
    let root = dunce::canonicalize(&root).unwrap_or(root);
    let found = on_worker(move |cancelled| {
        let snapshot = index_for(&root).refresh(cancelled).ok()?;
        Some(usages::usages(&snapshot.graph, &usages::Request {
            symbols: &names,
            declared_in: None,
            used_in: None,
            roles: &[],
            tests: true,
            callers_depth: Some(1),
            max_sites: Some(0),
        }))
    });
    let found = tokio::time::timeout(TIME, found).await.ok()?.ok()??;
    let rows = found.iter().filter(|usages| usages.not_found.is_none()).flat_map(describe).collect::<Vec<_>>();
    if rows.is_empty() {
        return None;
    }
    let mut text = format!("Declared: {}. {MORE}", rows.join("; "));
    text.truncate(text.floor_char_boundary(MAX_BYTES));
    Some(text)
}