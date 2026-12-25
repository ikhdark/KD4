//! Owns the code item that encloses a match.

use serde_json::Value;

use crate::selector::line_index::SelectorSource;

#[allow(clippy::type_complexity)]
pub(super) fn resolve_enclosing_items(
    source: &SelectorSource<'_>,
    metadata: &crate::LogicalArtifactMetadata,
    enclosing: bool,
    context_lines: usize,
    indexed_matches: &[(usize, usize)],
) -> (bool, Vec<(usize, usize, usize, usize, Option<Value>)>) {
    let code_index = metadata.sections.iter().find(|section| section.id == "_code_index");
    let enrichment_available = !enclosing || match code_index {
        Some(index) => index.value.as_ref().is_some_and(|value| value["parse_complete"] == true),
        None => metadata.sections.iter().any(|section| section.id.starts_with("code:"))
            && metadata.sections.iter().any(|section| section.id == "outline"
                && section.value.as_ref().is_some_and(|value| value["parse_complete"] == true)),
    };
    let contexts = indexed_matches.iter().map(|&(match_start, match_end)| {
        let line = source.line_at(match_start as u64);
        let end_line = source.line_at(match_end.saturating_sub(1) as u64).max(line);
        let mut start = line.saturating_sub(context_lines).max(1);
        let mut end = end_line.saturating_add(context_lines).min(source.line_count());
        let mut enclosing_item = None;
        if enclosing && let Some((section, range)) = metadata.sections.iter()
            .filter(|section| section.id.starts_with("code:") && (code_index.is_none()
                || section.value.as_ref().is_some_and(|value| value.get("_code_identity").is_some())))
            .filter_map(|section| section.canonical_range.map(|range| (section, range)))
            .filter(|(_, range)| range.start <= match_start as u64 && match_end as u64 <= range.end)
            .min_by_key(|(_, range)| range.len())
        {
            start = start.min(source.line_at(range.start));
            end = end.max(source.line_at(range.end.saturating_sub(1)));
            // New snapshots retain identity on each range rather than
            // serializing the directory for searches. Old snapshots still
            // recover identity from their retained outline.
            enclosing_item = section.value.as_ref()
                .and_then(|value| value.get("_code_identity"))
                .cloned()
                .or_else(|| metadata.sections.iter()
                .filter(|page| page.id == "outline" || page.id.starts_with("outline:"))
                .filter_map(|page| page.value.as_ref()?.get("items")?.as_array())
                .flatten()
                .find(|item| item["id"] == section.id.as_str())
                .map(|item| {
                    let mut identity = serde_json::json!({"qualified_name": item["qualified_name"], "kind": item["kind"],
                        "start_line": item["start_line"], "end_line": item["end_line"]});
                    // Preserve the same parser uncertainty as symbol selectors,
                    // including when this search reuses an immutable snapshot.
                    if item["syntax_error"] == true {
                        identity["syntax_error"] = Value::Bool(true);
                    }
                    identity
                }));
        }
        (line, end_line, start, end, enclosing_item)
    }).collect::<Vec<_>>();
    (enrichment_available, contexts)
}
