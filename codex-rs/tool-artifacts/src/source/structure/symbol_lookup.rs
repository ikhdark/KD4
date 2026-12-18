//! Deadline-bounded symbol, enclosing-item and diagnostic candidate lookup.
use std::time::Instant;

use super::{CodeItem, FileSelector, PARSE_LIMIT_MESSAGE, StructureSelector};
use crate::{ReadToolOutputError, ToolOutputSelector};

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
pub(super) struct SymbolRequest<'a> {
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
    pub(super) fn new(name: &'a str) -> Self {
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

pub(super) fn excerpt(text: &str) -> &str {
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

pub(super) fn lookup_candidates(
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
pub(super) fn resolve_item<'a>(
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
