//! Opt-in structural selection over the same parser and bytes as code sections.
use std::time::Duration;
use std::time::Instant;

use codex_tools::CanonicalToolResult;
use serde::Deserialize;
use serde::Serialize;

use super::code_sections;
use super::code_sections::CodeItem;
use super::markdown_sections;
use crate::ReadToolOutputError;
use crate::ToolOutputSelector;

mod symbol_lookup;

use symbol_lookup::{SymbolRequest, excerpt, lookup_candidates, resolve_item};

// Derived syntax only: this cache never authenticates a filesystem read. The
// caller has already acquired and hashed its canonical bytes. Path remains in
// the key because linked module identities depend on source context. The
// parser/schema revision is binary-local, so a new build starts with no cache.
struct ParsedSource {
    path: String,
    sha256: String,
    items: std::sync::Arc<[CodeItem]>,
    bytes: usize,
}

static PARSED_SOURCES: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<ParsedSource>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));
const PARSED_SOURCE_CACHE_BYTES: usize = 16 * 1024 * 1024;

// The newest error-free tree for a path, with the exact text it was parsed
// from, so a later version of that file reparses only what changed. Derived
// syntax like the items above: it authenticates nothing, and what can be
// reused is decided from the retained text, never from the path.
struct RetainedTree {
    path: String,
    source: std::sync::Arc<str>,
    tree: tree_sitter::Tree,
}

static RETAINED_TREES: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<RetainedTree>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));
// Bounds the retained text, which bounds the trees. Counting the vendored
// parser's allocations over this repository's Rust, Python and JavaScript, a
// tree takes 23 to 27 bytes per byte of text (39 for the worst file), so
// this holds about 20 MiB, on the order of the item cache above.
const RETAINED_TREE_SOURCE_BYTES: usize = 768 * 1024;
const RETAINED_TREE_LIMIT: usize = 8;

fn retain_tree(path: &str, source: &str, tree: tree_sitter::Tree) {
    let entry = RetainedTree { path: path.into(), source: source.into(), tree };
    // Declared before the guard: displaced trees free their nodes unlocked.
    let mut displaced = Vec::new();
    let mut retained = RETAINED_TREES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(index) = retained.iter().position(|other| other.path == entry.path) {
        displaced.extend(retained.remove(index));
    }
    while retained.len() >= RETAINED_TREE_LIMIT || retained.iter().map(|other| other.source.len())
        .sum::<usize>().saturating_add(entry.source.len()) > RETAINED_TREE_SOURCE_BYTES
    {
        let Some(oldest) = retained.pop_front() else { break };
        displaced.push(oldest);
    }
    retained.push_back(entry);
}


fn parsed_source(path: &str, source: &str, sha256: &str, deadline: Instant) -> Option<(std::sync::Arc<[CodeItem]>, bool)> {
    if let Some(items) = PARSED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.path == path && entry.sha256 == sha256)
        .map(|entry| entry.items.clone())
    {
        return Some((items, true));
    }
    // Parsing and allocation never hold the cache lock. Concurrent cold misses
    // may parse twice rather than serialize unrelated readers behind a parser.
    // An earlier version of this path seeds the parse. The copies taken under
    // the lock share the retained text and tree nodes.
    let basis = RETAINED_TREES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.path == path)
        .map(|entry| (entry.source.clone(), entry.tree.clone()));
    let (items, complete, tree) = code_sections::parse_with_basis(
        path, source, sha256, deadline,
        basis.as_ref().map(|(source, tree)| (&**source, tree)),
    )?;
    drop(basis);
    if Instant::now() >= deadline {
        return None;
    }
    let bytes = path.len().saturating_add(sha256.len()).saturating_add(
        items.iter().map(|item| {
            std::mem::size_of::<CodeItem>() + item.id.capacity() + item.name.capacity()
                + item.qualified_name.capacity() + item.signature.capacity()
                + item.linked_path.as_ref().map_or(0, String::capacity)
                + item.trait_method_alias.as_ref().map_or(0, String::capacity)
                + item.linked_path_candidates.capacity() * std::mem::size_of::<String>()
                + item.linked_path_candidates.iter().map(String::capacity).sum::<usize>()
        }).sum::<usize>(),
    );
    let items: std::sync::Arc<[CodeItem]> = items.into();
    // Timeout/failure and recovered syntax must never become a complete hit.
    if complete && bytes <= PARSED_SOURCE_CACHE_BYTES {
        let mut cache = PARSED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.iter().any(|entry| entry.path == path && entry.sha256 == sha256) {
            while cache.len() >= 32 || cache.iter().map(|entry| entry.bytes).sum::<usize>()
                .saturating_add(bytes) > PARSED_SOURCE_CACHE_BYTES
            { cache.pop_front(); }
            cache.push_back(ParsedSource { path: path.into(), sha256: sha256.into(), items: items.clone(), bytes });
        }
    }
    // By the same rule a recovered tree never seeds a later parse. One file
    // takes at most half of the retained text.
    if complete && source.len() <= RETAINED_TREE_SOURCE_BYTES / 2 {
        retain_tree(path, source, tree);
    }
    Some((items, complete))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FileSelector {
    Structure(StructureSelector),
    Exact(ToolOutputSelector),
}

const FILE_SELECTOR_KINDS: &str =
    "bytes, lines, tail, search, section, json_pointer, structured, symbol or enclosing";

/// Decodes as `#[serde(untagged)]` did (structure, then exact), but a
/// rejection names the selector's own problem. Untagged decoding said only
/// "did not match any variant", so a guessed kind was retried blind.
impl<'de> Deserialize<'de> for FileSelector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let kind = value.get("kind").and_then(serde_json::Value::as_str);
        // The outline is advertised as a section; models also spell it as its
        // own kind. Only that bare spelling is an alias.
        if kind == Some("outline") && value.as_object().is_some_and(|fields| fields.len() == 1) {
            return Ok(Self::Exact(ToolOutputSelector::Section {
                id: "outline".to_string(),
            }));
        }
        let structure = match StructureSelector::deserialize(&value) {
            Ok(selector) => return Ok(Self::Structure(selector)),
            Err(error) => error,
        };
        let exact = match ToolOutputSelector::deserialize(&value) {
            Ok(selector) => return Ok(Self::Exact(selector)),
            Err(error) => error,
        };
        Err(serde::de::Error::custom(match kind {
            Some("symbol" | "enclosing") => structure.to_string(),
            Some("bytes" | "lines" | "tail" | "section" | "json_pointer" | "structured" | "search") => exact.to_string(),
            Some(other) => format!(
                "unsupported read_file selector kind `{}`; use one of {FILE_SELECTOR_KINDS} ({{\"kind\":\"section\",\"id\":\"outline\"}} lists Rust/Python/JavaScript items or Markdown headings)",
                other.chars().take(64).collect::<String>()
            ),
            None => {
                format!("read_file selectors need a string `kind`: one of {FILE_SELECTOR_KINDS}")
            }
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StructureSelector {
    Symbol {
        name: String,
    },
    Enclosing {
        line: usize,
    },
}

const PARSE_LIMIT_MESSAGE: &str = "symbol, enclosing and enclosing search require .rs, .py or JavaScript (.js, .mjs, .cjs, .jsx); sections also support .md and .markdown. Parsing and selection must finish within the time limit; use lines or ordinary search otherwise";

pub fn resolve_batch(
    path: &str,
    canonical: &mut CanonicalToolResult,
    selectors: Option<Vec<FileSelector>>,
) -> (
    Option<Vec<ToolOutputSelector>>,
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
) {
    let Some(selectors) = selectors else {
        return (None, Vec::new(), Vec::new());
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let needs_items = selectors.iter().any(needs_structure);
    let needs_sections = selectors.iter().any(|selector| matches!(
        selector, FileSelector::Exact(ToolOutputSelector::Section { .. } |
            ToolOutputSelector::Search { enclosing: true, .. })
    ));
    let needs_outline = selectors.iter().any(|selector| matches!(
        selector, FileSelector::Exact(ToolOutputSelector::Section { id }) if is_outline(id)
    ));
    let source = needs_items.then(|| std::str::from_utf8(&canonical.bytes).ok()).flatten();
    let parsed = source.and_then(|source| parsed_source(path, source, &canonical.sha256, deadline));
    let parse_complete = parsed.as_ref().map(|(_, complete)| *complete);
    let items = parsed.as_ref().map(|(items, _)| items.as_ref());
    let mut sections_ready = false;
    let mut outline_ready = false;
    let mut has_markdown = false;
    if let Some(items) = items {
        if needs_sections && let Some(sections) =
            code_sections::item_sections(items, parse_complete == Some(true), deadline)
        {
            canonical.sections = sections;
            sections_ready = true;
        }
        if needs_outline && sections_ready && let Some(outline) =
            annotated_outline(items, parse_complete == Some(true), canonical.exact_bytes, deadline)
        {
            canonical.sections.extend(outline);
            outline_ready = true;
        }
    } else if needs_sections && let Some(sections) = source.and_then(|source|
        markdown_sections::sections(path, source, &canonical.sha256, deadline, needs_outline))
    {
        canonical.sections = sections;
        has_markdown = true;
        sections_ready = true;
        outline_ready = needs_outline;
    }

    if (items.is_some() || has_markdown) && !outline_ready {
        // Authenticated snapshot recovery may ask for an outline or enclosing
        // search later. Persist the parse locator, not every unrequested row.
        canonical.sections.push(codex_tools::ToolProjectionSection {
            id: DEFERRED_STRUCTURE.into(),
            value: Some(serde_json::json!({"path":path, "markdown":has_markdown})),
            exact_bytes: 0,
            inclusion: codex_tools::ToolProjectionInclusion::Directory,
            canonical_range: None,
            children: Vec::new(),
            recovery_chunk_bytes: None,
        });
    }

    let mut resolved = Vec::new();
    let mut failures = Vec::new();
    let mut bindings = Vec::new();
    // All failure identities are preserved by index. Optional candidates and
    // excerpts share a separate byte allowance across the entire batch.
    let mut diagnostic_bytes: usize = 16 * 1024;
    let mut import_bytes = 1024 * 1024;
    for (index, selector) in selectors.into_iter().enumerate() {
        let request = match &selector {
            FileSelector::Structure(StructureSelector::Symbol { name })
                if items.is_some() && Instant::now() < deadline =>
                Some(SymbolRequest::new(name)),
            _ => None,
        };
        let available = match &selector {
            FileSelector::Exact(ToolOutputSelector::Section { id }) =>
                sections_ready && (!is_outline(id) || outline_ready),
            FileSelector::Exact(ToolOutputSelector::Search { enclosing: true, .. }) =>
                sections_ready && !has_markdown,
            FileSelector::Structure(_) => items.is_some() && Instant::now() < deadline,
            _ => true,
        };
        let result = if available {
            resolve_item(items.unwrap_or_default(), &selector, request.as_ref(), deadline)
        } else {
            Err(ReadToolOutputError::InvalidRange(PARSE_LIMIT_MESSAGE.into()))
        };
        match result {
            Ok((resolved_selector, item)) => {
                if let Some(item) = item {
                    let mut binding = serde_json::json!({"selector_index":index,
                        "resolved_selectors":[resolved_selector], "kind":item.kind,
                        "start_line":item.start_line, "end_line":item.end_line,
                        "parse_complete":parse_complete == Some(true)});
                    if !item.qualified_name.is_empty() && item.qualified_name.len() <= 1024 {
                        binding["qualified_name"] = item.qualified_name.as_str().into();
                    }
                    if item.syntax_error {
                        binding["syntax_error"] = true.into();
                    }
                    bindings.push(binding);
                }
                resolved.push(resolved_selector);
            }
            Err(error) => {
                if let FileSelector::Exact(mut search @ ToolOutputSelector::Search { .. }) =
                    selector.clone()
                {
                    // Enrichment failure must not suppress ordinary search.
                    if let ToolOutputSelector::Search { enclosing, .. } = &mut search {
                        *enclosing = false;
                    }
                    resolved.push(search);
                }
                let mut message = error.for_model();
                let (mut candidates, candidate_count) = if let Some(items) = items
                    && diagnostic_bytes > 0 && Instant::now() < deadline
                {
                    lookup_candidates(items, request.as_ref(), &selector, source.unwrap_or_default(),
                        &mut import_bytes, deadline, &mut message)
                } else {
                    (Vec::new(), 0)
                };
                if parse_complete == Some(false) {
                    message.push_str(" The parser recovered only part of this source; use exact bytes or lines for complete coverage.");
                }
                let (mut echoed, mut selector_excerpt) = match &selector {
                    FileSelector::Structure(StructureSelector::Symbol { name }) =>
                        (serde_json::json!({"kind":"symbol", "name":excerpt(name)}),
                         name.len() > excerpt(name).len()),
                    FileSelector::Exact(ToolOutputSelector::Section { id }) =>
                        (serde_json::json!({"kind":"section", "id":excerpt(id)}),
                         id.len() > excerpt(id).len()),
                    FileSelector::Exact(ToolOutputSelector::Search { query, .. })
                        if query.len() > excerpt(query).len() =>
                            (serde_json::json!({"kind":"search", "query":excerpt(query)}), true),
                    other => (serde_json::json!(other), false),
                };
                let echo_bytes = serde_json::to_vec(&echoed).map_or(usize::MAX, |bytes| bytes.len());
                if let Some(remaining) = diagnostic_bytes.checked_sub(echo_bytes) {
                    diagnostic_bytes = remaining;
                } else {
                    echoed = serde_json::json!({"kind": echoed["kind"]});
                    selector_excerpt = true;
                }
                let mut failure = serde_json::json!({"selector_index":index, "selector":echoed,
                    "status":"invalid_selector", "complete":false,
                    "message":"Structural lookup failed; use the original selector index to retry.",
                    "source_sha256":canonical.sha256, "candidates":[],
                    "omitted_candidates":candidate_count,
                    "parse_complete":parse_complete == Some(true)});
                if selector_excerpt {
                    failure["selector_excerpt"] = true.into();
                }
                let charge = |value: &serde_json::Value, budget: &mut usize| {
                    let size = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
                    if let Some(remaining) = budget.checked_sub(size.saturating_add(1)) {
                        *budget = remaining;
                        true
                    } else {
                        false
                    }
                };
                let detail = serde_json::Value::String(message);
                if charge(&detail, &mut diagnostic_bytes) {
                    failure["message"] = detail;
                }
                candidates.retain(|candidate| charge(candidate, &mut diagnostic_bytes));
                failure["omitted_candidates"] = (candidate_count - candidates.len()).into();
                failure["candidates"] = candidates.into();
                failures.push(failure);
            }
        }
    }
    (Some(resolved), failures, bindings)
}

pub(crate) const DEFERRED_STRUCTURE: &str = "_deferred_source_structure";

/// Recreate only the requested metadata from authenticated retained bytes.
/// This never visits the original path or trusts it as filesystem authority.
pub(crate) fn deferred_sections(
    path: &str,
    markdown: bool,
    snapshot: &[u8],
    sha256: &str,
    include_outline: bool,
) -> Option<Vec<codex_tools::ToolProjectionSection>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let source = std::str::from_utf8(snapshot).ok()?;
    if markdown {
        return markdown_sections::sections(path, source, sha256, deadline, include_outline);
    }
    let (items, complete) = parsed_source(path, source, sha256, deadline)?;
    let mut sections = code_sections::item_sections(&items, complete, deadline)?;
    if include_outline {
        sections.extend(annotated_outline(&items, complete, snapshot.len() as u64, deadline)?);
    }
    Some(sections)
}

fn annotated_outline(
    items: &[CodeItem],
    parse_complete: bool,
    exact_bytes: u64,
    deadline: Instant,
) -> Option<Vec<codex_tools::ToolProjectionSection>> {
    let mut outline = code_sections::code_outline_sections(items, deadline)?;
    for section in &mut outline {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(value) = section.value.as_mut() {
            value["parse_complete"] = parse_complete.into();
            if !parse_complete {
                value["warning"] = "Parser recovery omitted unindexed syntax; use exact bytes or lines for full source coverage.".into();
                value["fallback"] = serde_json::json!({"kind":"bytes", "start":0, "end":exact_bytes});
            }
        }
    }
    Some(outline)
}

pub(crate) fn is_outline(id: &str) -> bool {
    id == "outline" || id.starts_with("outline:")
}

fn needs_structure(selector: &FileSelector) -> bool {
    matches!(selector, FileSelector::Structure(_) | FileSelector::Exact(
        ToolOutputSelector::Section { .. } | ToolOutputSelector::Search { enclosing: true, .. }
    ))
}
