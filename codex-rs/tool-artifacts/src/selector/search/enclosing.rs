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
    let enrichment_available = !enclosing || metadata.sections.iter().any(|section| {
        section.id == "_code_index"
            && section.value.as_ref().is_some_and(|value| value["parse_complete"] == true)
    });
    let contexts = indexed_matches.iter().map(|&(match_start, match_end)| {
        let line = source.line_at(match_start as u64);
        let end_line = source.line_at(match_end.saturating_sub(1) as u64).max(line);
        let mut start = line.saturating_sub(context_lines).max(1);
        let mut end = end_line.saturating_add(context_lines).min(source.line_count());
        let mut enclosing_item = None;
        // Only items carry an identity; an import does not enclose anything.
        if enclosing && let Some((range, identity, _)) = metadata.sections.iter()
            .filter_map(|section| {
                let value = section.value.as_ref()?;
                let inline_value = value.get("_inline_value").is_some();
                Some((section.canonical_range?, value.get("_code_identity")?, inline_value))
            })
            .filter(|(range, ..)| range.start <= match_start as u64 && match_end as u64 <= range.end)
            .min_by_key(|(range, _, inline_value)| (*inline_value, range.len()))
        {
            start = start.min(source.line_at(range.start));
            end = end.max(source.line_at(range.end.saturating_sub(1)));
            enclosing_item = Some(identity.clone());
        }
        (line, end_line, start, end, enclosing_item)
    }).collect::<Vec<_>>();
    (enrichment_available, contexts)
}
