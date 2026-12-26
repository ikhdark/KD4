//! Opt-in structural selection over the same parser and bytes as code sections.
use codex_protocol::artifact::script_pages::serialized_len;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::artifact::EnclosureStatus;
use codex_tools::CanonicalToolResult;

use super::code_sections;
use super::code_sections::CodeItem;
use super::code_sections::outline_budget::MAX_OUTLINE_BYTES;
use super::{markdown_sections, toml_sections};
use super::structural_metrics::{self, Limit, Mode, Observation, Operation};
use crate::ToolOutputSelector;

mod file_selector;
mod parse_cache;
mod symbol_lookup;

pub const INVALID_SELECTOR_STATUS: &str = "invalid_selector";

use symbol_lookup::{LookupError, SymbolRequest, excerpt, lookup_candidates, resolve_item};
pub use file_selector::FileSelector;
pub use file_selector::StructureSelector;
use parse_cache::parsed_source;

fn parse_limit_message() -> String {
    format!("symbol, enclosing and enclosing search require .rs, .py, JavaScript (.js, .mjs, .cjs, .jsx), TypeScript (.ts, .mts, .cts, .tsx), or PowerShell (.ps1, .psm1); sections also support .md, .markdown and TOML tables (.toml up to {} KiB). Parsing and selection must finish within the time limit. {STRUCTURE_REMAINS_UNVERIFIED}", toml_sections::MAX_BYTES / 1024)
}

const TOML_INDEX_UNAVAILABLE: &str = "TOML table index unavailable.";
const STRUCTURE_REMAINS_UNVERIFIED: &str =
    "Recover the full requested extent with exact source reads. Plain matches are not structural evidence.";
const PARSER_RECOVERED_PART: &str =
    " The parser recovered only part of this source; use exact bytes or lines for complete coverage.";
const STRUCTURAL_LOOKUP_FAILED: &str = "Structural lookup failed; use the original selector index to retry.";

fn incomplete_structure(reason: &str) -> String {
    format!("{reason} {STRUCTURE_REMAINS_UNVERIFIED}")
}

fn ambiguous_enclosure(line: impl std::fmt::Display) -> String {
    format!(
        "multiple code items share line {line}. Use the intended item's verified qualified symbol name. \
         If no qualified name is available, use a line verified to identify that same item uniquely. \
         Otherwise report the ambiguity."
    )
}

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
    let mut metrics = if needs_items {
        structural_metrics::request(path, &canonical.sha256, canonical.bytes.len(), Operation::Select)
    } else {
        Observation::default()
    };
    let requested = selectors.iter().filter(|selector| needs_structure(selector)).count();
    let parsed = source.and_then(|source| parsed_source(path, source, &canonical.sha256, deadline, &mut metrics));
    let parse_complete = parsed.as_ref().map(|(_, complete)| *complete);
    let items = parsed.as_ref().map(|(items, _)| items.as_ref());
    let mut sections_ready = false;
    let mut outline_ready = false;
    let mut has_markdown = false;
    let mut has_toml = false;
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
    } else if needs_sections && toml_sections::supported(path) {
        if canonical.bytes.len() > toml_sections::MAX_BYTES {
            metrics.limit = Some(Limit::TomlBytes.label().into());
        } else if needs_outline || selectors.iter().any(|selector| matches!(selector,
            FileSelector::Exact(ToolOutputSelector::Section { .. })))
        {
            metrics.mode = Some(Mode::Toml.label().into());
            if let Some(sections) = source.and_then(|source|
                toml_sections::sections(source, &canonical.sha256, deadline, needs_outline))
            {
                canonical.sections = sections;
                has_toml = true;
                sections_ready = true;
                outline_ready = needs_outline;
            }
        }
    } else if needs_sections && let Some(sections) = source.and_then(|source|
        markdown_sections::sections(path, source, &canonical.sha256, deadline, needs_outline))
    {
        canonical.sections = sections;
        has_markdown = true;
        metrics.mode = Some(Mode::Markdown.label().into());
        sections_ready = true;
        outline_ready = needs_outline;
    }

    if (items.is_some() || has_markdown || has_toml) && !outline_ready {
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

    let mut missing_sections = 0;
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
                Some(SymbolRequest::new(name, code_sections::is_powershell(path))),
            _ => None,
        };
        let available = match &selector {
            FileSelector::Exact(ToolOutputSelector::Section { id }) =>
                sections_ready && (!is_outline(id) || outline_ready),
            FileSelector::Exact(ToolOutputSelector::Search { enclosing: true, .. }) =>
                sections_ready && !has_markdown && !has_toml,
            FileSelector::Structure(_) => items.is_some() && Instant::now() < deadline,
            _ => true,
        };
        let result = if available {
            resolve_item(items.unwrap_or_default(), &selector, request.as_ref(), deadline,
                metrics.ambiguous_count.get_or_insert(0))
        } else {
            let reason = match metrics.limit.as_deref() {
                Some(limit) if limit == Limit::OutlineBytes.label() => incomplete_structure(&format!(
                    "Structural index exceeded its {} MiB metadata budget.", MAX_OUTLINE_BYTES / (1024 * 1024),
                )),
                _ if Instant::now() >= deadline => incomplete_structure("Structural selection exceeded its two-second deadline."),
                _ if metrics.mode.as_deref() == Some(Mode::Toml.label()) && !has_toml =>
                    incomplete_structure(TOML_INDEX_UNAVAILABLE),
                _ => parse_limit_message(),
            };
            Err(LookupError::InvalidRange(reason))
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
                // Exact sections pass through to the range selector. Preserve its
                // NotFound status, but don't count an absent ID as a resolution.
                if let ToolOutputSelector::Section { id } = &resolved_selector
                    && !canonical.sections.iter().any(|section| section.id == *id
                        && id != "_code_index" && id != DEFERRED_STRUCTURE)
                {
                    missing_sections += 1;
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
                    metrics.fallback = Some("text".into());
                    resolved.push(search);
                }
                let (mut message, enclosure_status) = match error {
                    LookupError::NoEnclosure(line) => (
                        format!("no enclosing code item at line {line}"),
                        EnclosureStatus::NotFound,
                    ),
                    LookupError::AmbiguousEnclosure(line) => (
                        ambiguous_enclosure(line),
                        EnclosureStatus::Ambiguous,
                    ),
                    LookupError::InvalidRange(message) => (message, EnclosureStatus::Incomplete),
                };
                let (mut candidates, candidate_count, scanned) = if let Some(items) = items
                    && diagnostic_bytes > 0 && Instant::now() < deadline
                {
                    lookup_candidates(items, request.as_ref(), &selector, source.unwrap_or_default(),
                        &mut import_bytes, deadline, &mut message)
                } else {
                    (Vec::new(), 0, false)
                };
                if parse_complete == Some(false) {
                    message.push_str(PARSER_RECOVERED_PART);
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
                let echo_bytes = serialized_len(&echoed).unwrap_or(usize::MAX);
                if let Some(remaining) = diagnostic_bytes.checked_sub(echo_bytes) {
                    diagnostic_bytes = remaining;
                } else {
                    echoed = serde_json::json!({"kind": echoed["kind"]});
                    selector_excerpt = true;
                }
                let mut failure = serde_json::json!({"selector_index":index, "selector":echoed,
                    "status":INVALID_SELECTOR_STATUS, "complete":false,
                    "message":STRUCTURAL_LOOKUP_FAILED,
                    "source_sha256":canonical.sha256, "candidates":[],
                    "omitted_candidates":candidate_count,
                    "parse_complete":parse_complete == Some(true)});
                if let FileSelector::Structure(StructureSelector::Enclosing { line }) = &selector {
                    // An interrupted scan, recovery or incomplete echo cannot prove absence.
                    let status = if *line > 0 && parse_complete == Some(true) && scanned && !selector_excerpt {
                        enclosure_status
                    } else {
                        EnclosureStatus::Incomplete
                    };
                    failure["enclosure_status"] = serde_json::json!(status);
                }
                if selector_excerpt {
                    failure["selector_excerpt"] = true.into();
                }
                let charge = |value: &serde_json::Value, budget: &mut usize| {
                    let size = serialized_len(value).unwrap_or(usize::MAX);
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
                if items.is_some() && !scanned {
                    failure["omitted_candidates"] = serde_json::Value::Null;
                    metrics.truncated = Some(true);
                } else {
                    failure["omitted_candidates"] = (candidate_count - candidates.len()).into();
                }
                if candidate_count > candidates.len() || selector_excerpt {
                    metrics.truncated = Some(true);
                }
                failure["candidates"] = candidates.into();
                failures.push(failure);
            }
        }
    }
    if needs_items {
        metrics.selector_count = Some(requested as u64);
        let failed = failures.len() + missing_sections;
        metrics.failed_count = Some(failed as u64);
        metrics.result_count = Some(requested.saturating_sub(failed) as u64);
        metrics.complete = Some(failed == 0 && (has_markdown || has_toml || parse_complete == Some(true)));
        structural_metrics::finish(metrics, deadline);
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
    if toml_sections::supported(path) {
        return toml_sections::sections(source, sha256, deadline, include_outline);
    }
    if markdown {
        return markdown_sections::sections(path, source, sha256, deadline, include_outline);
    }
    let mut metrics = structural_metrics::request(path, sha256, snapshot.len(), Operation::Deferred);
    let result = (|| {
        let (items, complete) = parsed_source(path, source, sha256, deadline, &mut metrics)?;
        let mut sections = code_sections::item_sections(&items, complete, deadline)?;
        if include_outline {
            sections.extend(annotated_outline(&items, complete, snapshot.len() as u64, deadline)?);
        }
        metrics.complete = Some(complete);
        Some(sections)
    })();
    metrics.complete.get_or_insert(false);
    structural_metrics::finish(metrics, deadline);
    result
}

const PARSER_OMITTED_SYNTAX: &str =
    "Parser recovery omitted unindexed syntax; use the exact byte selection in fallback for full source coverage, not the partial outline.";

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
                value["warning"] = PARSER_OMITTED_SYNTAX.into();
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
