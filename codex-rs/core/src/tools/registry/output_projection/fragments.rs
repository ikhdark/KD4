//! Owns which typed fragments a projection shows.

use std::collections::HashMap;
use std::collections::HashSet;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionRange;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionSection;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use serde_json::Value;

use super::ProjectionSelectionFacts;
use super::ProjectionSelectionMode;
use codex_tools::ToolOutputProjectionMetadata;
use crate::tools::registry::output_projection::ProjectionMaterialization;

fn fragment_id(index: usize, fragment: &ToolOutputProjectionFragment) -> String {
    fragment.id.clone().unwrap_or_else(|| format!("fragment:{index}"))
}

pub(super) fn canonical_projection_sections(
    canonical: &CanonicalToolResult,
    fragments: &[ToolOutputProjectionFragment],
    selection: &ProjectionSelectionFacts,
    predetermined_ranges: &[ToolOutputProjectionRange],
    predetermined_json_pointers: &[ToolOutputProjectionJsonPointer],
) -> Vec<ToolProjectionSection> {
    let selected = selection.selected_ids.iter().collect::<HashSet<_>>();
    let partial = selection.partial_ids.iter().collect::<HashSet<_>>();
    let line_ranges = canonical_line_ranges(
        canonical,
        predetermined_ranges.iter().map(|range| (range.start_line, range.end_line)),
    );
    let declared_ranges = predetermined_ranges
        .iter()
        .zip(&line_ranges)
        .filter_map(|(range, canonical_range)| {
            canonical_range.map(|canonical_range| (range.id.as_str(), canonical_range))
        })
        .chain(predetermined_json_pointers.iter().filter_map(|selector| {
            canonical
                .json_pointers
                .range(&selector.pointer)
                .map(|range| (selector.id.as_str(), range))
        }))
        .collect::<HashMap<_, _>>();
    let mut cursor = 0_usize;
    let mut search_budget = canonical.bytes.len().saturating_mul(4);
    let mut sections = fragments
        .iter()
        .enumerate()
        .filter_map(|(index, fragment)| {
            let id = fragment_id(index, fragment);
            let range = declared_ranges.get(id.as_str()).copied().or_else(|| {
                let bytes = &canonical.bytes[cursor..];
                if fragment.text.is_empty() || bytes.len() > search_budget {
                    return None;
                }
                let offset = memchr::memmem::find(bytes, fragment.text.as_bytes());
                search_budget = search_budget.saturating_sub(
                    offset.map_or(bytes.len(), |offset| offset.saturating_add(fragment.text.len())),
                );
                offset.map(|offset| {
                    let start = cursor + offset;
                    let end = start + fragment.text.len();
                    cursor = end;
                    CanonicalByteRange::new(start as u64, end as u64)
                })
            })?;
            Some(ToolProjectionSection {
                exact_bytes: range.len(),
                inclusion: if selected.contains(&id) && !partial.contains(&id) {
                    ToolProjectionInclusion::Included
                } else {
                    ToolProjectionInclusion::Omitted
                },
                // `selected_text` is the sole inline copy. Section metadata is
                // an address directory, never a second payload copy.
                value: None,
                canonical_range: Some(range),
                children: Vec::new(),
                recovery_chunk_bytes: None,
                id,
            })
        })
        .collect::<Vec<_>>();

    let mut section_ids = sections
        .iter()
        .map(|section| section.id.clone())
        .collect::<HashSet<_>>();
    for (range, canonical_range) in predetermined_ranges.iter().zip(line_ranges) {
        if section_ids.insert(range.id.clone())
            && let Some(canonical_range) = canonical_range
        {
            sections.push(omitted_projection_section(
                range.id.clone(),
                canonical_range,
            ));
        }
    }
    for selector in predetermined_json_pointers {
        if section_ids.insert(selector.id.clone())
            && let Some(range) = canonical.json_pointers.range(&selector.pointer)
        {
            sections.push(omitted_projection_section(
                selector.id.clone(),
                range,
            ));
        }
    }

    if canonical.kind == CanonicalToolResultKind::Json {
        const MAX_TOP_LEVEL_JSON_SECTIONS: usize = 64;
        for (pointer, range) in canonical.json_pointers.root_children(MAX_TOP_LEVEL_JSON_SECTIONS) {
            let id = format!("json:{pointer}");
            if section_ids.insert(id.clone()) {
                sections.push(omitted_projection_section(id, range));
            }
        }
    }

    if sections.is_empty() {
        sections.push(omitted_projection_section(
            "result".to_string(),
            CanonicalByteRange::new(0, canonical.exact_bytes),
        ));
    }
    sections
}

/// Resolve the requested boundaries in ascending order. Keep only the
/// requested offsets, even when the canonical output is newline-dense.
pub(super) fn canonical_line_ranges(
    canonical: &CanonicalToolResult,
    ranges: impl IntoIterator<Item = (usize, usize)>,
) -> Vec<Option<CanonicalByteRange>> {
    let mut offsets = Vec::new();
    let mut boundaries = Vec::new();
    for (first, last) in ranges {
        let index = offsets.len();
        offsets.push((None, canonical.exact_bytes));
        if first != 0 && last >= first {
            boundaries.push((first - 1, index, false));
            boundaries.push((last, index, true));
        }
    }
    boundaries.sort_unstable();
    let mut starts = std::iter::once(0).chain(
        memchr::memchr_iter(b'\n', &canonical.bytes)
            .map(|index| index as u64 + 1)
            .take_while(|offset| *offset < canonical.exact_bytes),
    );
    let mut previous = None;
    for (line, index, is_end) in boundaries {
        let offset = match previous {
            Some((previous_line, offset)) if previous_line == line => offset,
            _ => {
                let skip = previous.map_or(line, |(previous_line, _)| line - previous_line - 1);
                let Some(offset) = starts.nth(skip) else {
                    break;
                };
                previous = Some((line, offset));
                offset
            }
        };
        if is_end {
            offsets[index].1 = offset;
        } else {
            offsets[index].0 = Some(offset);
        }
    }
    offsets
        .into_iter()
        .map(|(start, end)| start.map(|start| CanonicalByteRange::new(start, end)))
        .collect()
}

fn omitted_projection_section(
    id: String,
    canonical_range: CanonicalByteRange,
) -> ToolProjectionSection {
    ToolProjectionSection {
        id,
        value: None,
        exact_bytes: canonical_range.len(),
        inclusion: ToolProjectionInclusion::Omitted,
        canonical_range: Some(canonical_range),
        children: Vec::new(),
        recovery_chunk_bytes: None,
    }
}

const PROJECTION_FRAGMENT_KIND_ORDER: [ToolOutputProjectionFragmentKind; 4] = [
    ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
    ToolOutputProjectionFragmentKind::ValidationFailureOrFinalSummary,
    ToolOutputProjectionFragmentKind::ProcessFinalStatus,
    ToolOutputProjectionFragmentKind::ContextualSpillableText,
];

pub(super) fn distinct_fragment_bytes_exceed(
    fragments: &[ToolOutputProjectionFragment],
    token_limit: usize,
) -> bool {
    let byte_limit = codex_utils_string::approx_bytes_for_tokens(token_limit);
    let mut seen = HashSet::new();
    let mut bytes = 0usize;
    fragments.iter().filter(|fragment| seen.insert(*fragment)).any(|fragment| {
        bytes = bytes.saturating_add(fragment.text.len());
        bytes > byte_limit
    })
}

fn unique_projection_fragments(
    fragments: &[ToolOutputProjectionFragment],
) -> Vec<(usize, &ToolOutputProjectionFragment)> {
    let mut seen = HashSet::new();
    fragments.iter().enumerate().filter(|(_, fragment)| seen.insert(*fragment)).collect()
}

fn typed_fragment_facts(
    available_fragments: usize,
    unique: &[(usize, &ToolOutputProjectionFragment)],
    selected_ids: Vec<String>,
    partial_ids: Vec<String>,
) -> ProjectionSelectionFacts {
    let selected = selected_ids.iter().collect::<HashSet<_>>();
    let omitted_inline_ids = unique.iter()
        .map(|(index, fragment)| fragment_id(*index, fragment))
        .filter(|id| !selected.contains(id))
        .collect();
    ProjectionSelectionFacts {
        mode: ProjectionSelectionMode::TypedFragments,
        available_fragments,
        selected_fragments: selected_ids.len(),
        exact_duplicates_removed: available_fragments.saturating_sub(unique.len()),
        selected_ids,
        omitted_inline_ids,
        partial_ids,
    }
}

pub(super) fn full_typed_fragment_facts(fragments: &[ToolOutputProjectionFragment]) -> ProjectionSelectionFacts {
    let unique = unique_projection_fragments(fragments);
    let selected_ids = PROJECTION_FRAGMENT_KIND_ORDER.into_iter().flat_map(|kind| {
        unique.iter().filter(move |(_, fragment)| fragment.kind == kind && !fragment.text.is_empty())
    }).map(|(index, fragment)| fragment_id(*index, fragment)).collect();
    typed_fragment_facts(fragments.len(), &unique, selected_ids, Vec::new())
}

pub(super) fn select_typed_projection_fragments(
    fragments: &[ToolOutputProjectionFragment],
    token_limit: usize,
) -> (String, ProjectionSelectionFacts) {
    let unique = unique_projection_fragments(fragments);
    let active_headings = PROJECTION_FRAGMENT_KIND_ORDER
        .iter()
        .filter(|kind| unique.iter().any(|(_, fragment)| fragment.kind == **kind))
        .map(|kind| fragment_section_heading(*kind))
        .collect::<Vec<_>>();
    // Approximate-token counting carries per-call framing overhead. Count the
    // headings as the single string they will become so eleven small typed
    // sections do not incorrectly consume the entire budget before payloads.
    let headings_tokens = approx_token_count(&active_headings.join("\n\n"));
    let section_budget = token_limit
        .saturating_sub(headings_tokens)
        .checked_div(active_headings.len().max(1))
        .unwrap_or(0);
    let demands = PROJECTION_FRAGMENT_KIND_ORDER.map(|kind| {
        unique
            .iter()
            .filter(|(_, fragment)| fragment.kind == kind)
            .map(|(_, fragment)| approx_token_count(&fragment.text).saturating_add(1))
            .sum::<usize>()
    });
    let mut allocations = demands.map(|demand| demand.min(section_budget));
    let mut spare = token_limit
        .saturating_sub(headings_tokens)
        .saturating_sub(allocations.iter().sum::<usize>());
    for (allocation, demand) in allocations.iter_mut().zip(demands) {
        let extra = spare.min(demand.saturating_sub(*allocation));
        *allocation += extra;
        spare -= extra;
    }
    let mut sections = Vec::new();
    let mut selected_ids = Vec::new();
    let mut partial_ids = Vec::new();

    for (kind, allocation) in PROJECTION_FRAGMENT_KIND_ORDER.into_iter().zip(allocations) {
        let section_fragments = unique
            .iter()
            .filter(|(_, fragment)| fragment.kind == kind)
            .copied()
            .collect::<Vec<_>>();
        if section_fragments.is_empty() {
            continue;
        }
        let mut remaining_budget = allocation;
        let mut bounded_fragments = Vec::new();
        for (index, fragment) in section_fragments {
            if remaining_budget == 0 {
                break;
            }
            let separator_tokens = usize::from(!bounded_fragments.is_empty());
            if remaining_budget <= separator_tokens {
                break;
            }
            remaining_budget = remaining_budget.saturating_sub(separator_tokens);
            let bounded = if token_limit == usize::MAX {
                fragment.text.to_string()
            } else if let Some(source) = &fragment.shell_output {
                crate::tools::shell_output_summary::summarize_shell_output_with_source(
                    &fragment.text,
                    source.exit_code,
                    false,
                    crate::tools::shell_output_summary::ShellOutputSummaryOptions {
                        applied_token_limit: Some(remaining_budget),
                        command_text: source.command_text.as_deref(),
                        is_check: source.is_check,
                    },
                    source
                        .streams
                        .as_ref()
                        .map(|(stdout, stderr)| (stdout.as_str(), stderr.as_str())),
                )
                .map(|summary| summary.text)
                .unwrap_or_else(|| {
                    codex_utils_output_truncation::truncate_text_with_line_markers(
                        &fragment.text,
                        remaining_budget,
                    )
                })
            } else if fragment.id.as_deref() == Some("output")
                && fragment.kind == ToolOutputProjectionFragmentKind::ContextualSpillableText
            {
                codex_utils_output_truncation::truncate_text_with_line_markers(
                    &fragment.text,
                    remaining_budget,
                )
            } else {
                bounded_fragment_text(&fragment.text, remaining_budget)
            };
            if bounded.is_empty() {
                continue;
            }
            remaining_budget = remaining_budget.saturating_sub(approx_token_count(&bounded));
            let id = fragment_id(index, fragment);
            let original: &str = &fragment.text;
            if bounded.as_str() != original {
                partial_ids.push(id.clone());
            }
            selected_ids.push(id);
            bounded_fragments.push(bounded);
        }
        if bounded_fragments.is_empty() {
            continue;
        }
        sections.push(format!(
            "{}\n{}",
            fragment_section_heading(kind),
            bounded_fragments.join("\n")
        ));
    }

    let selected_text = sections.join("\n\n");
    let selected_tokens = approx_token_count(&selected_text);
    if selected_tokens > token_limit && token_limit > 0 {
        return select_typed_projection_fragments(
            fragments,
            token_limit.saturating_sub(selected_tokens - token_limit),
        );
    }
    (
        selected_text,
        typed_fragment_facts(fragments.len(), &unique, selected_ids, partial_ids),
    )
}

pub(super) fn bounded_fragment_text(text: &str, token_budget: usize) -> String {
    let bounded = truncate_text_to_token_ceiling(text, token_budget);
    if !bounded.is_empty() || token_budget == 0 || text.is_empty() {
        return bounded;
    }
    // The generic middle-truncation marker can consume an extremely small
    // fair-share budget. Typed projection still needs one whole, attributable
    // fragment per active section, so fall back to the longest exact prefix
    // that fits without a marker.
    let mut prefix = String::new();
    for ch in text.chars() {
        prefix.push(ch);
        if approx_token_count(&prefix) > token_budget {
            prefix.pop();
            break;
        }
    }
    prefix
}

fn fragment_section_heading(kind: ToolOutputProjectionFragmentKind) -> &'static str {
    match kind {
        ToolOutputProjectionFragmentKind::ErrorOrDiagnostic => "[errors and diagnostics]",
        ToolOutputProjectionFragmentKind::ValidationFailureOrFinalSummary => "[validation]",
        ToolOutputProjectionFragmentKind::ProcessFinalStatus => "[process final status]",
        ToolOutputProjectionFragmentKind::ContextualSpillableText => "[context]",
    }
}

pub(super) fn select_fragments(
    metadata: &ToolOutputProjectionMetadata,
    materialization: ProjectionMaterialization,
    applied_token_limit: usize,
) -> (bool, Option<String>, ProjectionSelectionFacts) {
    let mut typed_projection_bounded = false;
    let (typed_projected_text, selection_facts) =
        if materialization == ProjectionMaterialization::InlineCarrier {
            (
                None,
                ProjectionSelectionFacts {
                    mode: crate::tools::registry::output_projection::ProjectionSelectionMode::InlineContinuationCarrier,
                    available_fragments: metadata.fragments.len(),
                    selected_fragments: metadata.fragments.len(),
                    exact_duplicates_removed: 0,
                    selected_ids: metadata
                        .fragments
                        .iter()
                        .filter_map(|fragment| fragment.id.clone())
                        .collect(),
                    omitted_inline_ids: Vec::new(),
                    partial_ids: Vec::new(),
                },
            )
        } else if metadata.fragments.is_empty() {
            (
                None,
                ProjectionSelectionFacts {
                    mode: crate::tools::registry::output_projection::ProjectionSelectionMode::GenericFallback,
                    available_fragments: 0,
                    selected_fragments: 0,
                    exact_duplicates_removed: 0,
                    selected_ids: Vec::new(),
                    omitted_inline_ids: Vec::new(),
                    partial_ids: Vec::new(),
                },
            )
        } else if materialization == ProjectionMaterialization::AdmissionOnly {
            // Admission delivers the producer's packet. Only its directory
            // uses the deduplicated fragment identities, never rendered text.
            (None, full_typed_fragment_facts(&metadata.fragments))
        } else {
            // If distinct raw fragment bytes alone exceed the carrier
            // ceiling, a full rendered candidate cannot fit even before its
            // headings and envelope. Avoid materializing it; the serializer
            // can still refit directly from the original fragments.
            typed_projection_bounded =
                distinct_fragment_bytes_exceed(&metadata.fragments, applied_token_limit);
            let ceiling = if typed_projection_bounded { applied_token_limit } else { usize::MAX };
            let (text, facts) = select_typed_projection_fragments(&metadata.fragments, ceiling);
            (Some(text), facts)
        };
    (typed_projection_bounded, typed_projected_text, selection_facts)
}

pub(super) fn drop_essential_diagnostics(fragments: &mut Vec<ToolOutputProjectionFragment>, essential: &Value) {
    // A diagnostic explicitly carried under its own essential key is
    // already present even at the smallest budget. Don't print or charge
    // it again at the expense of distinct diagnostics and output.
    if fragments.iter().any(|fragment| {
        fragment.kind != ToolOutputProjectionFragmentKind::ErrorOrDiagnostic
    }) {
        fragments.retain(|fragment| {
            fragment.kind != ToolOutputProjectionFragmentKind::ErrorOrDiagnostic
                || !fragment.id.as_deref().is_some_and(|id| {
                    matches!(id, "repair_notice" | "output_decoding_notice")
                        && essential.get(id).and_then(Value::as_str) == Some(fragment.text.as_ref())
                })
        });
    }
}
