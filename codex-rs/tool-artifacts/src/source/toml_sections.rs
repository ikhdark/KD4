//! Physical TOML tables, in source order rather than merged document order.
//! Quoted keys, repeated array members and multiline strings are parser-owned.
use std::time::Instant;

use codex_tools::{CanonicalByteRange, ToolProjectionInclusion, ToolProjectionSection};
use serde::Serialize;

use super::code_sections::outline_sections;

// Document::parse has no cancellation hook. Bound that indivisible operation.
pub(super) const MAX_BYTES: usize = 256 * 1024;

pub(super) fn supported(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("toml"))
}

#[derive(Serialize)]
struct TableSection<'a> {
    id: String,
    name: &'a str,
    kind: &'static str,
    start_line: usize,
    end_line: usize,
    canonical_range: CanonicalByteRange,
}

pub(super) fn sections(
    source: &str, sha256: &str, deadline: Instant, include_outline: bool,
) -> Option<Vec<ToolProjectionSection>> {
    if source.len() > MAX_BYTES || Instant::now() >= deadline {
        return None;
    }
    let document = toml_edit::Document::parse(source).ok()?;
    let mut pending = vec![document.as_table()];
    let mut headers = Vec::new();
    while let Some(table) = pending.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        if !std::ptr::eq(table, document.as_table()) && !table.is_implicit() && !table.is_dotted() {
            let span = table.span()?;
            let header = source.get(span.clone())?;
            if !header.starts_with('[') || !header.ends_with(']') {
                return None;
            }
            headers.push((span.start, header));
        }
        for (_, item) in table.iter() {
            if let Some(child) = item.as_table() {
                pending.push(child);
            } else if let Some(array) = item.as_array_of_tables() {
                pending.extend(array.iter());
            }
        }
    }
    headers.sort_unstable_by_key(|(start, _)| *start);
    let mut rows = Vec::new();
    let mut sections = Vec::new();
    let mut previous = 0;
    let mut line = 1;
    for (index, &(start, name)) in headers.iter().enumerate() {
        if Instant::now() >= deadline {
            return None;
        }
        let end = headers.get(index + 1).map_or(source.len(), |next| next.0);
        line += memchr::memchr_iter(b'\n', &source.as_bytes()[previous..start]).count();
        previous = start;
        let bytes = source.get(start..end)?.as_bytes();
        let end_line = line + memchr::memchr_iter(b'\n', bytes).count()
            - usize::from(bytes.ends_with(b"\n"));
        let id = format!("toml:{sha256}:{start}");
        let canonical_range = CanonicalByteRange::new(start as u64, end as u64);
        sections.push(ToolProjectionSection {
            id: id.clone(),
            value: None,
            exact_bytes: bytes.len() as u64,
            inclusion: ToolProjectionInclusion::Included,
            canonical_range: Some(canonical_range),
            children: Vec::new(),
            recovery_chunk_bytes: None,
        });
        rows.push(TableSection {
            id, name, start_line: line, end_line, canonical_range,
            kind: if name.starts_with("[[") { "array_table" } else { "table" },
        });
    }
    if include_outline {
        sections.extend(outline_sections(rows.iter(), deadline)?);
    }
    (Instant::now() < deadline).then_some(sections)
}
