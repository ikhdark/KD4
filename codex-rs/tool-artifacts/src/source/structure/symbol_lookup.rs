//! Deadline-bounded symbol, enclosing-item and diagnostic candidate lookup.
use std::time::Instant;

use super::{CodeItem, FileSelector, StructureSelector, parse_limit_message};
use crate::ToolOutputSelector;

pub(super) enum LookupError {
    NoEnclosure(usize),
    AmbiguousEnclosure(usize),
    InvalidRange(String),
}

fn enclosing<'a>(
    items: &'a [CodeItem], line: usize, deadline: Instant, ambiguous_count: &mut u64,
) -> Result<&'a CodeItem, LookupError> {
    let candidates = || {
        within_deadline(items, deadline)
            .filter(|item| item.kind != "import" && line > 0
                && item.start_line <= line && line <= item.end_line)
    };
    let item = candidates()
        .min_by_key(|item| (item.inline_value, item.end - item.start))
        .ok_or_else(|| {
            if Instant::now() >= deadline { lookup_timeout() } else {
                LookupError::NoEnclosure(line)
            }
        })?;
    if candidates().any(|other| other.inline_value == item.inline_value
        && (other.start > item.start || other.end < item.end))
    {
        *ambiguous_count += 1;
        return Err(LookupError::AmbiguousEnclosure(line));
    }
    Ok(item)
}

// Prepare selector-derived keys once, including the diagnostic-only spelling.
pub(super) struct SymbolRequest<'a> {
    name: &'a str,
    rust_suffix: String,
    rust_path: bool,
    powershell: bool,
    shell_name_chars: usize,
    python_suffix: String,
    impl_request: bool,
    trait_request: bool,
    compact_header: Option<(String, String)>,
    identifiers: std::collections::BTreeSet<&'a str>,
    leaf: &'a str,
}

// Case-insensitive spelling only. Do not equate multi-character expansions
// or strip explicit scope prefixes from a declaration.
fn shell_equal(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    let fold = |ch: char| {
        let mut upper = ch.to_uppercase();
        let first = upper.next().unwrap_or(ch);
        if upper.next().is_some() { ch } else { first }
    };
    a.chars().map(fold).eq(b.chars().map(fold))
}

// A qualifier may itself contain paths, e.g. <Type as de::Visitor<'de>>.
// Only split a path at the outer level, never inside a trait or computed key.
fn qualified_suffix(qualified: &str, suffix: &str) -> bool {
    let Some(prefix) = qualified.strip_suffix(suffix) else { return false };
    let rust = suffix.starts_with("::");
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut previous = ' ';
    for ch in prefix.chars() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == delimiter {
                quote = None;
            }
        } else {
            match ch {
                '"' | '`' => quote = Some(ch),
                '\'' if !rust => quote = Some(ch),
                '(' | '[' | '{' => depth += 1,
                '<' if rust => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                '>' if rust && previous != '-' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        previous = ch;
    }
    depth == 0 && quote.is_none()
}

// Canonical names take precedence over fallback spellings. Within either
// group, an exact qualified owner wins over a matching suffix.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchRank {
    AliasSuffix,
    AliasExact,
    Direct,
    Exact,
}

fn split_impl_request(name: &str) -> Option<(&str, &str)> {
    fn is_impl(header: &str) -> bool {
        header.strip_prefix("impl").is_some_and(|rest|
            rest.starts_with('<') || rest.starts_with(char::is_whitespace))
    }
    std::iter::once(0)
        .chain(name.match_indices("::").map(|(index, _)| index + 2))
        .map(|index| name.split_at(index))
        .find(|(_, header)| is_impl(header))
}

fn identifier_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter(|token| !token.is_empty() && !matches!(*token, "impl" | "for" | "as"))
}

impl<'a> SymbolRequest<'a> {
    pub(super) fn new(name: &'a str, powershell: bool) -> Self {
        let parts = split_impl_request(name.trim());
        let impl_request = parts.is_some();
        let trait_request = name.starts_with('<') || name.contains("::<");
        let header = parts.and_then(|(_, text)| outline_impl_header(text));
        let compact_header = parts.map(|_| {
            let text = name.trim();
            let compact = compact_header(text.strip_suffix('{').unwrap_or(text).trim_end());
            let suffix = format!("::{compact}");
            (compact, suffix)
        });
        Self {
            name,
            rust_suffix: format!("::{name}"),
            rust_path: name.contains("::"),
            powershell,
            shell_name_chars: if powershell { name.chars().count() } else { 0 },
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

    fn match_rank(&self, item: &CodeItem) -> Option<MatchRank> {
        let qualified = &item.qualified_name;
        if item.is_import() || qualified.is_empty() || (item.kind == "impl" && !self.impl_request) {
            return None;
        }
        if self.powershell {
            if qualified != &item.name && shell_equal(qualified, self.name) {
                return Some(MatchRank::Exact);
            }
            // Dots may belong to a command name. A suffix must include
            // at least the whole leaf, never only part of a command token.
            if shell_equal(&item.name, self.name) {
                return Some(MatchRank::Direct);
            }
            // Case folding is one-to-one, but UTF-8 widths may differ. Locate
            // the only possible suffix before comparing a long dotted name.
            let (offset, separator) = qualified.char_indices().rev().nth(self.shell_name_chars)?;
            let owners = qualified.strip_suffix(&item.name)?;
            return (separator == '.' && offset < owners.len()
                && shell_equal(&qualified[offset + 1..], self.name))
                .then_some(MatchRank::Direct);
        }
        // A computed method name may contain dots or colons of its own.
        // A bare name is never an exact owner, nor can a suffix split it.
        if item.kind != "impl" && self.name.len() < item.name.len() {
            return None;
        }
        if qualified == self.name && (item.kind == "impl" || qualified != &item.name) {
            return Some(MatchRank::Exact);
        }
        if (item.kind != "impl" && item.name == self.name)
            || qualified_suffix(qualified, &self.rust_suffix)
            || qualified_suffix(qualified, &self.python_suffix)
        {
            return Some(MatchRank::Direct);
        }
        // Type::method without the trait owner, or an impl with its full source header.
        let alias_rank = |alias: &str, name: &str, suffix: &str| {
            if alias == name {
                Some(MatchRank::AliasExact)
            } else {
                qualified_suffix(alias, suffix).then_some(MatchRank::AliasSuffix)
            }
        };
        if self.rust_path {
            for alias in [&item.generic_alias, &item.trait_method_alias].into_iter().flatten() {
                if let Some(rank) = alias_rank(alias, self.name, &self.rust_suffix) {
                    return Some(rank);
                }
            }
        }
        if item.kind == "impl" && let Some((header, suffix)) = &self.compact_header {
            if let Some(rank) = alias_rank(&compact_header(qualified), header, suffix) {
                return Some(rank);
            }
            // Generic bounds and where clauses are promises about the actual
            // signature. Stripping them is useful for diagnostics only.
            if !item.signature_truncated && let Some((prefix, _)) = split_impl_request(qualified) {
                let signature = item.signature.strip_prefix("unsafe ").unwrap_or(&item.signature);
                return alias_rank(&compact_header(&format!("{prefix}{signature}")), header, suffix);
            }
        }
        None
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
    // Ignore formatting around punctuation, never token boundaries:
    // "impl A for B" is not "impl AforB". Keep quoted payloads literal.
    if text.contains('"') || text.contains("' '") {
        return text.to_owned();
    }
    let punctuation = |ch: char| matches!(ch, '<' | '>' | ':' | ',' | '&' | '+' | ';' | '(' | ')' | '[' | ']');
    let mut compact = String::with_capacity(text.len());
    for token in text.split_whitespace() {
        if !compact.is_empty() && !compact.ends_with(punctuation) && !token.starts_with(punctuation) {
            compact.push(' ');
        }
        compact.push_str(token);
    }
    compact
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

pub(super) fn excerpt(text: &str) -> &str {
    &text[..text.floor_char_boundary(text.len().min(96))]
}

fn display_symbol(name: &str) -> String {
    let prefix = excerpt(name);
    let omitted = if prefix.len() < name.len() { "…" } else { "" };
    format!("{prefix:?}{omitted}")
}

fn ambiguous_symbol_message(symbol: impl std::fmt::Display) -> String {
    format!("symbol {symbol} is ambiguous; use a qualified name such as Type::method or <Type as Trait>::method (Python/JavaScript/TypeScript/TSX/PowerShell: Class.method), or enclosing with a known line")
}

fn ambiguous_symbol(name: &str) -> LookupError {
    LookupError::InvalidRange(ambiguous_symbol_message(display_symbol(name)))
}

// A scan can stop early, but a stopped scan can never prove uniqueness or absence.
fn within_deadline(items: &[CodeItem], deadline: Instant) -> impl Iterator<Item = &CodeItem> {
    items.iter().enumerate().take_while(move |(index, _)| {
        index % 128 != 0 || Instant::now() < deadline
    }).map(|(_, item)| item)
}

const IMPORT_CANDIDATES_ARE_LEXICAL: &str =
    " Candidates are lexical token matches in import declarations, not resolved imports or re-exports. Check aliases, scope and cfg before following a possible owner.";
const IMPORT_SCAN_BUDGET_EXCEEDED: &str =
    " Some imports exceeded the diagnostic scan budget; use fixed-string search for the name.";
const OUTLINE_IS_A_SECTION: &str = " Request the outline as a section, not a symbol.";
const UNINDEXED_ITEMS: &str =
    " Assignments, fields, variants and generated items may not be indexed. Read the exact lines when known. Otherwise locate the original name with fixed-string search and verify the surrounding source before identifying the item.";
const NEARBY_ITEMS_ARE_NOT_ENCLOSURES: &str = " Candidates are nearby code items, not verified enclosures.";
const CANDIDATE_SEARCH_STOPPED: &str = " Candidate search stopped at the structural deadline.";

pub(super) fn lookup_candidates(
    items: &[CodeItem],
    request: Option<&SymbolRequest<'_>>,
    selector: &FileSelector,
    source: &str,
    import_bytes: &mut usize,
    deadline: Instant,
    message: &mut String,
) -> (Vec<serde_json::Value>, usize, bool) {
    let mut complete = true;
    let mut candidates = Vec::new();
    let mut count = 0;
    let mut push = |item: &CodeItem| {
        count += 1;
        let identity = if item.is_import() { &item.signature } else { &item.qualified_name };
        let truncated = item.is_import() && item.signature_truncated;
        if candidates.len() < 8 && identity.len() <= 1024 {
            candidates.push(serde_json::json!({"qualified_name":if truncated { format!("{identity}…") } else { identity.clone() },
                "selector":{"kind":"lines", "start":item.start_line, "end":item.end_line}}));
        }
    };
    if let Some(request) = request {
        let mut found = false;
        for item in within_deadline(items, deadline).filter(|item|
            request.match_rank(item).is_some() || request.similar_header(item))
        {
            found = true;
            push(item);
        }
        if !found && let Some((_, last)) =
            request.name.rsplit_once("::").or_else(|| request.name.rsplit_once('.'))
        {
            for item in within_deadline(items, deadline)
                .filter(|item| !item.qualified_name.is_empty() && !item.is_import()
                    && item.kind != "impl" && if request.powershell {
                        shell_equal(&item.name, last)
                    } else {
                        item.name == last
                    })
            {
                found = true;
                push(item);
            }
        }
        if !found {
            let mut skipped = false;
            for item in within_deadline(items, deadline).filter(|item| item.is_import()) {
                // Rust doc comments and cfg attributes precede the declaration.
                // The section ID records the parser node's original byte start.
                let Some(start) = item.id.rsplit_once(':')
                    .and_then(|(_, offset)| offset.parse::<usize>().ok())
                    .filter(|start| *start >= item.start)
                else { continue };
                let Some(import) = source.get(start..item.end) else { continue };
                if import.len() > *import_bytes {
                    skipped = true;
                    continue;
                }
                *import_bytes -= import.len();
                let leaf = if item.kind == "use" {
                    request.leaf.strip_prefix("r#").unwrap_or(request.leaf)
                } else {
                    request.leaf
                };
                if import.split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | '$')))
                    .any(|token| !token.is_empty() && token == leaf)
                {
                    found = true;
                    push(item);
                }
            }
            if found {
                message.push_str(IMPORT_CANDIDATES_ARE_LEXICAL);
            }
            if skipped {
                complete = false;
                message.push_str(IMPORT_SCAN_BUDGET_EXCEEDED);
            }
        }
        if !found && Instant::now() < deadline {
            if request.name.eq_ignore_ascii_case("outline") {
                count += 1;
                candidates.push(serde_json::json!({"qualified_name":"outline",
                    "selector":{"kind":"section", "id":"outline"}}));
                message.push_str(OUTLINE_IS_A_SECTION);
            } else {
                message.push_str(UNINDEXED_ITEMS);
            }
        }
    } else if let FileSelector::Structure(StructureSelector::Enclosing { line }) = selector {
        let mut nearest = Vec::with_capacity(8);
        for item in within_deadline(items, deadline).filter(|item| !item.is_import() && item.kind != "impl") {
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
            message.push_str(NEARBY_ITEMS_ARE_NOT_ENCLOSURES);
        }
    }
    if Instant::now() >= deadline {
        message.push_str(CANDIDATE_SEARCH_STOPPED);
    }
    (candidates, count, complete && Instant::now() < deadline)
}

/// Resolve one selector and its optional symbol/enclosing item binding.
pub(super) fn resolve_item<'a>(
    items: &'a [CodeItem],
    selector: &FileSelector,
    request: Option<&SymbolRequest<'_>>,
    deadline: Instant,
    ambiguous_count: &mut u64,
) -> Result<(ToolOutputSelector, Option<&'a CodeItem>), LookupError> {
    let item = match selector {
        FileSelector::Exact(selector) => return Ok((selector.clone(), None)),
        FileSelector::Structure(StructureSelector::Enclosing { line }) =>
            enclosing(items, *line, deadline, ambiguous_count)?,
        FileSelector::Structure(StructureSelector::Symbol { .. }) => {
            let request = request.ok_or_else(lookup_timeout)?;
            let mut best = None;
            let mut ambiguous = false;
            for item in within_deadline(items, deadline) {
                let Some(rank) = request.match_rank(item) else { continue };
                match best {
                    Some((prior, _)) if prior > rank => continue,
                    Some((prior, _)) if prior == rank => ambiguous = true,
                    _ => {
                        best = Some((rank, item));
                        ambiguous = false;
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(lookup_timeout());
            }
            if ambiguous {
                *ambiguous_count += 1;
                return Err(ambiguous_symbol(request.name));
            }
            best.map(|(_, item)| item).ok_or_else(|| LookupError::InvalidRange(
                format!("symbol {} not found (macros are not expanded)", display_symbol(request.name))))?
        }
    };
    if Instant::now() >= deadline {
        return Err(lookup_timeout());
    }
    Ok((ToolOutputSelector::Bytes { start: item.start as u64, end: item.end as u64 }, Some(item)))
}

fn lookup_timeout() -> LookupError {
    LookupError::InvalidRange(parse_limit_message())
}
