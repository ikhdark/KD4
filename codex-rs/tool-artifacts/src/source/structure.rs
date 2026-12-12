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

fn enclosing(items: &[CodeItem], line: usize, deadline: Instant) -> Result<&CodeItem, ReadToolOutputError> {
    let candidates = || {
        within_deadline(items, deadline)
            .filter(|item| line > 0 && item.start_line <= line && line <= item.end_line)
    };
    let item = candidates()
        .min_by_key(|item| item.end - item.start)
        .ok_or_else(|| {
            if Instant::now() >= deadline { lookup_timeout() } else {
                ReadToolOutputError::InvalidRange(format!("no enclosing code item at line {line}"))
            }
        })?;
    if candidates().any(|other| other.start > item.start || other.end < item.end) {
        return Err(ReadToolOutputError::InvalidRange(format!(
            "multiple code items share line {line}; use a symbol or a different line"
        )));
    }
    Ok(item)
}

// Prepare selector-derived keys once, including the diagnostic-only spelling.
struct SymbolRequest<'a> {
    name: &'a str,
    rust_suffix: String,
    python_suffix: String,
    impl_request: bool,
    trait_request: bool,
    compact_header: Option<(String, String)>,
    identifiers: std::collections::BTreeSet<&'a str>,
    leaf: &'a str,
}

fn is_impl_request(name: &str) -> bool {
    fn is_impl(header: &str) -> bool {
        header.strip_prefix("impl").is_some_and(|rest|
            rest.starts_with('<') || rest.starts_with(char::is_whitespace))
    }
    is_impl(name) || name.match_indices("::").any(|(index, _)| is_impl(&name[index + 2..]))
}

fn identifier_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter(|token| !token.is_empty() && !matches!(*token, "impl" | "for" | "as"))
}

impl<'a> SymbolRequest<'a> {
    fn new(name: &'a str) -> Self {
        let impl_request = is_impl_request(name.trim_start());
        let trait_request = name.starts_with('<') || name.contains("::<");
        let header = outline_impl_header(name);
        let compact_header = header.map(|header| {
            let compact = format!("impl{}", compact_header(header));
            let suffix = format!("::{compact}");
            (compact, suffix)
        });
        Self {
            name,
            rust_suffix: format!("::{name}"),
            python_suffix: format!(".{name}"),
            impl_request,
            trait_request,
            compact_header,
            identifiers: if impl_request || trait_request {
                identifier_tokens(header.unwrap_or(name)).collect()
            } else {
                Default::default()
            },
            leaf: name.rsplit([':', '.']).next().unwrap_or(name),
        }
    }

    fn direct(&self, item: &CodeItem) -> bool {
        !item.qualified_name.is_empty()
            && (item.kind != "impl" || self.impl_request)
            && ((item.kind != "impl" && item.name == self.name)
                || item.qualified_name == self.name
                || item.qualified_name.ends_with(&self.rust_suffix)
                || item.qualified_name.ends_with(&self.python_suffix))
    }

    // Type::method without the trait owner, or an impl with its full source header.
    fn alias(&self, item: &CodeItem) -> bool {
        (self.name.contains("::") && item.trait_method_alias.as_ref().is_some_and(
            |alias| alias == self.name || alias.ends_with(&self.rust_suffix),
        )) || (item.kind == "impl" && self.compact_header.as_ref().is_some_and(|(header, suffix)| {
            let qualified = compact_header(&item.qualified_name);
            qualified == *header || qualified.ends_with(suffix)
        }))
    }

    // Diagnostic only; not an executable alias.
    fn similar_header(&self, item: &CodeItem) -> bool {
        if self.identifiers.is_empty() || self.impl_request != (item.kind == "impl")
            || (!self.impl_request && !self.trait_request)
            || self.name.contains(" for ") != item.qualified_name.contains(" for ")
            || self.name.contains(" as ") != item.qualified_name.contains(" as ")
            || (!self.impl_request && self.name.rsplit("::").next() != Some(item.name.as_str()))
        {
            return false;
        }
        let candidate = identifier_tokens(&item.qualified_name)
            .collect::<std::collections::BTreeSet<_>>();
        self.identifiers.is_subset(&candidate)
    }
}

fn compact_header(text: &str) -> String {
    text.split_whitespace().collect()
}

/// Parse the bounds and where clause out of a source-style impl spelling.
/// A where token must be separated from the type rather than embedded in it.
fn outline_impl_header(name: &str) -> Option<&str> {
    let mut rest = name.trim().strip_prefix("impl")?;
    if !rest.starts_with('<') && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest = rest.trim_start();
    if let Some(parameters) = rest.strip_prefix('<') {
        let (mut depth, mut previous, mut end) = (1_usize, ' ', None);
        for (index, ch) in parameters.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' if previous != '-' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index);
                        break;
                    }
                }
                _ => {}
            }
            previous = ch;
        }
        rest = &parameters[end? + 1..];
    }
    let where_start = rest.match_indices("where").find_map(|(index, token)| {
        let before = rest[..index].chars().next_back();
        let after = rest[index + token.len()..].chars().next();
        let identifier = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '#');
        (before.is_some_and(|ch| !identifier(ch))
            && after.is_none_or(|ch| !identifier(ch)))
            .then_some(index)
    });
    let header = rest[..where_start.unwrap_or(rest.len())].trim().trim_end_matches('{').trim();
    (!header.is_empty()).then_some(header)
}

fn excerpt(text: &str) -> &str {
    &text[..text.floor_char_boundary(text.len().min(96))]
}

fn display_symbol(name: &str) -> String {
    let prefix = excerpt(name);
    let omitted = if prefix.len() < name.len() { "…" } else { "" };
    format!("{prefix:?}{omitted}")
}

fn ambiguous_symbol(name: &str) -> ReadToolOutputError {
    ReadToolOutputError::InvalidRange(format!(
        "symbol {} is ambiguous; use a qualified name such as Type::method or <Type as Trait>::method (Python/JavaScript: Class.method), or enclosing with a known line",
        display_symbol(name),
    ))
}

// A scan can stop early, but a stopped scan can never prove uniqueness or absence.
fn within_deadline(items: &[CodeItem], deadline: Instant) -> impl Iterator<Item = &CodeItem> {
    items.iter().enumerate().take_while(move |(index, _)| {
        index % 128 != 0 || Instant::now() < deadline
    }).map(|(_, item)| item)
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

fn lookup_candidates(
    items: &[CodeItem],
    request: Option<&SymbolRequest<'_>>,
    selector: &FileSelector,
    source: &str,
    import_bytes: &mut usize,
    deadline: Instant,
    message: &mut String,
) -> (Vec<serde_json::Value>, usize) {
    let mut candidates = Vec::new();
    let mut count = 0;
    let mut push = |item: &CodeItem| {
        count += 1;
        let identity = if item.kind == "use" { &item.signature } else { &item.qualified_name };
        if candidates.len() < 8 && identity.len() <= 1024 {
            candidates.push(serde_json::json!({"qualified_name":identity,
                "selector":{"kind":"lines", "start":item.start_line, "end":item.end_line}}));
        }
    };
    if let Some(request) = request {
        let mut found = false;
        for item in within_deadline(items, deadline).filter(|item|
            request.direct(item) || request.alias(item) || request.similar_header(item))
        {
            found = true;
            push(item);
        }
        if !found && let Some((_, last)) =
            request.name.rsplit_once("::").or_else(|| request.name.rsplit_once('.'))
        {
            for item in within_deadline(items, deadline)
                .filter(|item| !item.qualified_name.is_empty() && item.kind != "impl" && item.name == last)
            {
                found = true;
                push(item);
            }
        }
        if !found {
            let mut skipped = false;
            for item in within_deadline(items, deadline).filter(|item| item.kind == "use") {
                let Some(import) = source.get(item.start..item.end) else { continue };
                if import.len() > *import_bytes {
                    skipped = true;
                    continue;
                }
                *import_bytes -= import.len();
                if import.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                    .any(|token| !token.is_empty() && token == request.leaf)
                {
                    found = true;
                    push(item);
                }
            }
            if found {
                message.push_str(" Candidates are lexical token matches in use declarations, not resolved imports or re-exports. Check aliases, scope and cfg before following a possible owner.");
            }
            if skipped {
                message.push_str(" Some imports exceeded the diagnostic scan budget; use fixed-string search for the name.");
            }
        }
        if !found && Instant::now() < deadline {
            if request.name.eq_ignore_ascii_case("outline") {
                count += 1;
                candidates.push(serde_json::json!({"qualified_name":"outline",
                    "selector":{"kind":"section", "id":"outline"}}));
                message.push_str(" Request the outline as a section, not a symbol.");
            } else {
                message.push_str(" Assignments, fields, variants and generated items may not be indexed. Use fixed-string search or lines for exact source.");
            }
        }
    } else if let FileSelector::Structure(StructureSelector::Enclosing { line }) = selector {
        let mut nearest = Vec::with_capacity(8);
        for item in within_deadline(items, deadline).filter(|item| item.kind != "impl") {
            count += 1;
            if item.qualified_name.is_empty() || item.qualified_name.len() > 1024 {
                continue;
            }
            let distance = item.start_line.saturating_sub(*line).max(line.saturating_sub(item.end_line));
            let key = (distance, item.start_line);
            let at = nearest.partition_point(|(other_key, _)| *other_key <= key);
            if at < 8 {
                if nearest.len() == 8 {
                    nearest.pop();
                }
                nearest.insert(at, (key, item));
            }
        }
        candidates.extend(nearest.into_iter().map(|(_, item)| serde_json::json!({
            "qualified_name":item.qualified_name,
            "selector":{"kind":"lines","start":item.start_line,"end":item.end_line}
        })));
        if !candidates.is_empty() {
            message.push_str(" Candidates are nearby code items, not verified enclosures.");
        }
    }
    if Instant::now() >= deadline {
        message.push_str(" Candidate search stopped at the structural deadline.");
    }
    (candidates, count)
}

/// Resolve one selector and its optional symbol/enclosing item binding.
fn resolve_item<'a>(
    items: &'a [CodeItem],
    selector: &FileSelector,
    request: Option<&SymbolRequest<'_>>,
    deadline: Instant,
) -> Result<(ToolOutputSelector, Option<&'a CodeItem>), ReadToolOutputError> {
    let item = match selector {
        FileSelector::Exact(selector) => return Ok((selector.clone(), None)),
        FileSelector::Structure(StructureSelector::Enclosing { line }) =>
            enclosing(items, *line, deadline)?,
        FileSelector::Structure(StructureSelector::Symbol { .. }) => {
            let request = request.ok_or_else(lookup_timeout)?;
            // An exact qualified name outranks a suffix match; bare names
            // still require uniqueness across the entire index.
            let qualified = request.name.contains("::") || request.name.contains('.')
                || request.impl_request;
            let mut exact = None;
            let mut exact_ambiguous = false;
            let mut first = None;
            let mut ambiguous = false;
            for item in within_deadline(items, deadline).filter(|item| request.direct(item)) {
                if qualified && item.qualified_name == request.name {
                    exact_ambiguous |= exact.replace(item).is_some();
                }
                ambiguous |= first.replace(item).is_some();
            }
            if Instant::now() >= deadline {
                return Err(lookup_timeout());
            }
            if let Some(exact) = exact {
                if exact_ambiguous { return Err(ambiguous_symbol(request.name)); }
                exact
            } else if let Some(first) = first {
                if ambiguous { return Err(ambiguous_symbol(request.name)); }
                first
            } else {
                let mut aliases = within_deadline(items, deadline).filter(|item| request.alias(item));
                let first = aliases.next();
                if aliases.next().is_some() { return Err(ambiguous_symbol(request.name)); }
                if Instant::now() >= deadline { return Err(lookup_timeout()); }
                first.ok_or_else(|| ReadToolOutputError::InvalidRange(
                    format!("symbol {} not found (macros are not expanded)", display_symbol(request.name))))?
            }
        }
    };
    if Instant::now() >= deadline {
        return Err(lookup_timeout());
    }
    Ok((ToolOutputSelector::Bytes { start: item.start as u64, end: item.end as u64 }, Some(item)))
}

fn lookup_timeout() -> ReadToolOutputError {
    ReadToolOutputError::InvalidRange(PARSE_LIMIT_MESSAGE.into())
}
