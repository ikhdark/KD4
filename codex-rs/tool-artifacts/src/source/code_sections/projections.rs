//! Bounded item sections and paged outline projections.
use std::time::Instant;

use codex_tools::{CanonicalByteRange, ToolProjectionInclusion, ToolProjectionSection};
use serde::Serialize;
use serde_json::json;

use super::CodeItem;

fn is_import(item: &CodeItem) -> bool {
    matches!(item.kind, "use" | "import")
}

pub(in crate::source) fn item_sections(
    items: &[CodeItem],
    parse_complete: bool,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    let mut sections = Vec::with_capacity(items.len() + 1);
    for item in items {
        if Instant::now() >= deadline {
            return None;
        }
        let value = (!is_import(item)).then(|| {
            let mut identity = json!({
                "kind": item.kind,
                "start_line": item.start_line,
                "end_line": item.end_line,
            });
            if !item.qualified_name.is_empty() {
                identity["qualified_name"] = item.qualified_name.as_str().into();
            }
            if item.syntax_error {
                identity["syntax_error"] = true.into();
            }
            identity
        });
        sections.push(ToolProjectionSection {
            id: item.id.clone(),
            value: value.map(|identity| {
                let mut object = serde_json::Map::new();
                object.insert("_code_identity".into(), identity);
                serde_json::Value::Object(object)
            }),
            exact_bytes: (item.end - item.start) as u64,
            inclusion: ToolProjectionInclusion::Included,
            canonical_range: Some(CanonicalByteRange::new(item.start as u64, item.end as u64)),
            children: Vec::new(),
            recovery_chunk_bytes: None,
        });
    }
    sections.push(ToolProjectionSection {
        id: "_code_index".into(),
        value: Some(json!({"parse_complete": parse_complete})),
        exact_bytes: 0,
        inclusion: ToolProjectionInclusion::Directory,
        canonical_range: None,
        children: Vec::new(),
        recovery_chunk_bytes: None,
    });
    (Instant::now() < deadline).then_some(sections)
}

pub(in crate::source) fn code_outline_sections(
    items: &[CodeItem],
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    // Imports are not definitions: one row each used to fill the first pages
    // of a large file before any item. Their exact sections stay addressable;
    // the directory only summarizes where they are.
    const MAX_IMPORT_RANGES: usize = 16;
    let mut import_ranges = Vec::<(usize, usize, usize)>::new();
    let mut import_range_count = 0;
    let mut previous_was_import = false;
    let mut rows = Vec::new();
    for item in items {
        if Instant::now() >= deadline {
            return None;
        }
        let import = is_import(item);
        if !import && item.qualified_name.is_empty() {
            continue;
        }
        if import {
            if !previous_was_import {
                import_range_count += 1;
                if import_range_count <= MAX_IMPORT_RANGES {
                    import_ranges.push((item.start_line, item.end_line, 1));
                }
            } else if import_range_count <= MAX_IMPORT_RANGES
                && let Some(run) = import_ranges.last_mut()
            {
                run.1 = item.end_line;
                run.2 += 1;
            }
        } else {
            rows.push(item);
        }
        previous_was_import = import;
    }
    let mut outline = outline_sections(rows.into_iter(), deadline)?;
    if let Some(value) = outline.first_mut().and_then(|section| section.value.as_mut())
        && !import_ranges.is_empty()
    {
        value["import_ranges"] = import_ranges.iter()
            .map(|(start_line, end_line, count)| json!({"start_line": start_line, "end_line": end_line, "count": count}))
            .collect();
        if import_range_count > MAX_IMPORT_RANGES {
            value["omitted_import_ranges"] = (import_range_count - MAX_IMPORT_RANGES).into();
        }
    }
    (Instant::now() < deadline).then_some(outline)
}

/// Shared bounded directory pages; exact source ranges remain with their owner.
pub(in crate::source) fn outline_sections<'a, T: Serialize + 'a>(
    items: impl ExactSizeIterator<Item = &'a T>,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    outline_pages(items.len(), items.map(serde_json::to_value), deadline)
}

// Include brackets, commas, IDs, counts, source-completeness metadata and up to
// 16 import summaries in the page budget. At most 20 decimal digits per integer.
const OUTLINE_ROWS_BYTES: usize = 16 * 1024 - 2560;

fn serialized_size(value: &serde_json::Value) -> Option<usize> {
    #[derive(Default)]
    struct CountBytes(usize);
    impl std::io::Write for CountBytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = CountBytes::default();
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

fn prepare_outline_row(mut value: serde_json::Value) -> Option<(serde_json::Value, usize)> {
    let mut bytes = serialized_size(&value)?;
    if bytes > OUTLINE_ROWS_BYTES {
        // Exact IDs still address the full source item. Never abbreviate a
        // link into a path that looks valid but points somewhere else.
        let fields = value.as_object_mut()?;
        for (name, flag, limit) in [
            ("name", "name_truncated", 384),
            ("qualified_name", "qualified_name_truncated", 768),
        ] {
            if let Some(serde_json::Value::String(text)) = fields.get_mut(name)
                && text.len() > limit
            {
                text.truncate(text.floor_char_boundary(limit));
                fields.insert(flag.into(), true.into());
            }
        }
        bytes = serialized_size(&value)?;
        if bytes > OUTLINE_ROWS_BYTES {
            let fields = value.as_object_mut()?;
            let path = fields.shift_remove("linked_path");
            let candidates = fields.shift_remove("linked_path_candidates");
            if path.is_some() || candidates.is_some() {
                fields.insert("linked_paths_truncated".into(), true.into());
            }
            bytes = serialized_size(&value)?;
        }
    }
    (bytes <= OUTLINE_ROWS_BYTES).then_some((value, bytes))
}

fn outline_pages(
    total_items: usize,
    items: impl Iterator<Item = serde_json::Result<serde_json::Value>>,
    deadline: Instant,
) -> Option<Vec<ToolProjectionSection>> {
    let mut items = items.map(|item| prepare_outline_row(item.ok()?)).peekable();
    let mut sections = Vec::new();
    let mut start = 0;
    loop {
        let mut page = Vec::new();
        let mut bytes = 0usize;
        while page.len() < 64 {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(row) = items.peek() else { break };
            let (_, row_bytes) = row.as_ref()?;
            let total_bytes = bytes + *row_bytes + (!page.is_empty() as usize);
            if total_bytes > OUTLINE_ROWS_BYTES {
                break;
            }
            bytes = total_bytes;
            let (row, _) = items.next()??;
            page.push(row);
        }
        let end = start + page.len();
        let next = (end < total_items).then(|| format!("outline:{end}"));
        let mut value = serde_json::Map::new();
        value.insert("items".into(), serde_json::Value::Array(page));
        value.insert("total_items".into(), total_items.into());
        value.insert("next".into(), next.clone().into());
        value.insert("parse_complete".into(), true.into());
        sections.push(ToolProjectionSection {
            id: if start == 0 {
                "outline".into()
            } else {
                format!("outline:{start}")
            },
            value: Some(serde_json::Value::Object(value)),
            exact_bytes: 0,
            inclusion: ToolProjectionInclusion::Directory,
            canonical_range: None,
            children: next.into_iter().collect(),
            recovery_chunk_bytes: None,
        });
        if end == total_items {
            return (Instant::now() < deadline).then_some(sections);
        }
        start = end;
    }
}
