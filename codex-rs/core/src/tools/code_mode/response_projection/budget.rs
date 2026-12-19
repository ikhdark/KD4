use codex_code_mode::OutputAttribution as NativeOutputAttribution;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::resolve_output_limits;
use serde_json::Value as JsonValue;

use super::code_mode_text_content;
use super::code_mode_text_content_iter;

type ProjectedPacket = (Vec<FunctionCallOutputContentItem>, bool, Vec<(usize, usize)>);

pub(super) fn fit_code_mode_controls(
    items: Vec<FunctionCallOutputContentItem>,
    status: Option<&FunctionCallOutputContentItem>,
    output_loss: Option<&FunctionCallOutputContentItem>,
    requested: usize,
    initial_controls: Vec<FunctionCallOutputContentItem>,
    truncate: impl Fn(Vec<FunctionCallOutputContentItem>, usize, usize, Option<usize>) -> ProjectedPacket,
    missing_controls: impl Fn(&[FunctionCallOutputContentItem]) -> Vec<FunctionCallOutputContentItem>,
) -> (ProjectedPacket, Vec<FunctionCallOutputContentItem>) {
    let measure = |body: &[FunctionCallOutputContentItem], controls: &[FunctionCallOutputContentItem]| {
        let text = code_mode_text_content_iter(
            status.into_iter().chain(output_loss).chain(body).chain(controls),
        );
        codex_utils_output_truncation::model_token_count(&text)
    };
    let initial_budget = requested
        .saturating_sub(measure(&[], &initial_controls))
        .saturating_sub(1);
    let candidate = truncate(items.clone(), initial_budget, initial_budget, Some(initial_budget));
    let controls = missing_controls(&candidate.0);
    if measure(&candidate.0, &controls) <= requested {
        return (candidate, controls);
    }
    // A cut can remove a handle or change tokenization at a section join.
    // Refit once using every possible control. If mandatory facts alone
    // exceed the soft budget, omit all discretionary text, not the handles.
    let all_controls = missing_controls(&[]);
    let reserved = measure(&[], &all_controls);
    let budget = requested.saturating_sub(reserved).saturating_sub(1);
    let candidate = truncate(items.clone(), budget, budget, Some(budget));
    let controls = missing_controls(&candidate.0);
    if measure(&candidate.0, &controls) <= requested {
        return (candidate, controls);
    }
    let (mut body, truncated, omitted) = truncate(items, 0, 0, Some(0));
    body.retain(|item| !matches!(item, FunctionCallOutputContentItem::InputText { text } if text.is_empty()));
    ((body, truncated, omitted), all_controls)
}

/// Internal recovery selector for a truncated cell. `start`/`end` span every
/// omitted line; `ranges` (only with several gaps) lists just the omitted
/// lines, so recovery pages skip the shown lines between gaps (recorded
/// recoveries re-read up to 17% already-shown bytes, audit 2026-10-28).
pub(super) fn omitted_line_selector(mut ranges: Vec<(usize, usize)>) -> Option<JsonValue> {
    ranges.retain(|(start, end)| start <= end);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let (start, end) = (merged.first()?.0, merged.last()?.1);
    let mut selector = serde_json::json!({"kind":"lines", "start":start, "end":end});
    if merged.len() > 1 {
        selector["ranges"] = serde_json::json!(merged);
    }
    Some(selector)
}

pub(super) fn truncate_code_mode_result_at_lines(
    items: Vec<FunctionCallOutputContentItem>,
    max_output_tokens: Option<usize>,
    outcome: OutputOutcome,
    hard_limit: usize,
    (diagnostic_index, source_lines): (Option<usize>, Option<(usize, usize)>),
    recovery_whole_limit: Option<usize>,
    attribution: &[Option<NativeOutputAttribution>],
) -> (
    Vec<FunctionCallOutputContentItem>,
    bool,
    Vec<(usize, usize)>,
) {
    let attribution = |index: usize| attribution.get(index).and_then(Option::as_ref);
    let diagnostic_text = code_mode_text_content(&items);
    let requested_limit =
        max_output_tokens.unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
    let hard_limit = hard_limit.min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
    let limits = resolve_output_limits(
        Some(requested_limit),
        outcome,
        None,
        &diagnostic_text,
        hard_limit,
    );
    // Avoid a recovery round trip when retaining the whole packet costs at
    // most one third more than its soft budget. Larger packets still use the
    // original budget, and neither a zero budget nor a hard cap is relaxed.
    // Recovered bytes have already been acquired. Admit a fitting default
    // recovery packet whole, rather than ask the model to fetch its cut again.
    // Inspect only printed output here: unprinted script data costs no extra
    // tokenization. Explicit budgets retain the existing one-third allowance.
    let whole_packet_limit = recovery_whole_limit
        .unwrap_or_else(|| limits.applied_limit.saturating_add(limits.applied_limit / 3))
        .min(hard_limit);
    if diagnostic_index.is_none()
        && items.len() <= 1
        && items
            .iter()
            .all(|item| matches!(item, FunctionCallOutputContentItem::InputText { .. }))
    {
        let (offset, total) = source_lines.unwrap_or((0, diagnostic_text.lines().count()));
        let (truncated, omitted_lines) =
            truncate_code_mode_text(
                &diagnostic_text,
                limits.applied_limit,
                whole_packet_limit,
                offset,
                total,
                attribution(0),
            );
        let omitted = truncated != diagnostic_text;
        // Keep original item boundaries for a fitting packet, including empty
        // items. The zero-budget path retains its existing empty projection.
        if !omitted && limits.applied_limit != 0 {
            return (items, false, Vec::new());
        }
        return (
            vec![FunctionCallOutputContentItem::InputText { text: truncated }],
            omitted,
            omitted_lines.into_iter().collect(),
        );
    }

    if limits.applied_limit != 0
        && codex_utils_output_truncation::model_token_count_capped(
            &diagnostic_text, whole_packet_limit,
        ) <= whole_packet_limit
    {
        return (items, false, Vec::new());
    }
    if let Some(error_index) = diagnostic_index {
        return truncate_code_mode_failure(items, error_index, limits.applied_limit, source_lines, attribution);
    }
    truncate_code_mode_text_items(items, limits.applied_limit, source_lines, attribution)
}

fn truncate_code_mode_text(
    text: &str,
    limit: usize,
    whole_packet_limit: usize,
    offset: usize,
    total: usize,
    attribution: Option<&NativeOutputAttribution>,
) -> (String, Option<(usize, usize)>) {
    use codex_utils_output_truncation::{OutputAttribution, SearchRecord, SourceFrame};
    let Some(attribution) = attribution.filter(|a| a.source_frames.len() <= 256 && a.search_records.len() <= 256) else {
        return codex_utils_output_truncation::truncate_model_text_at_lines_with_limits(
            text, limit, whole_packet_limit, offset, total, None,
        );
    };
    let source_frames = attribution.source_frames.iter().map(|frame| SourceFrame {
        label_start: frame.label_start,
        body_start: frame.body_start,
        body_end: frame.body_end,
    }).collect::<Vec<_>>();
    let search_records = attribution.search_records.iter().map(|record| SearchRecord {
        start: record.start,
        end: record.end,
        path: &record.path,
        hits: record.hits,
    }).collect::<Vec<_>>();
    codex_utils_output_truncation::truncate_model_text_with_attribution(
        text, limit, whole_packet_limit, offset, total, None,
        OutputAttribution { source_frames: &source_frames, search_records: &search_records },
    )
}

/// Preserve each registered text result and its position relative to media.
/// Complete small results yield their unused share before large ones truncate.
/// Returns each item's omitted line range separately: lines between two gaps
/// were shown, so recovery must not name them again.
fn truncate_code_mode_text_items<'a>(
    items: Vec<FunctionCallOutputContentItem>,
    token_limit: usize,
    source_lines: Option<(usize, usize)>,
    attribution: impl Fn(usize) -> Option<&'a NativeOutputAttribution>,
) -> (Vec<FunctionCallOutputContentItem>, bool, Vec<(usize, usize)>) {
    let costs = items.iter().enumerate().filter_map(|(index, item)| match item {
        FunctionCallOutputContentItem::InputText { text } => {
            // Counts above the full pool cannot change any item's share.
            Some((index, codex_utils_output_truncation::model_token_count_capped(text, token_limit)))
        }
        _ => None,
    }).collect::<Vec<_>>();
    let mut order = costs.clone();
    order.sort_by_key(|(index, cost)| (*cost, *index));
    let mut budgets = vec![0; items.len()];
    // Each visible nonempty text needs at least one token plus a join.
    // Do not charge joins for placeholders that will not be displayed.
    let visible = costs.iter().filter(|(_, cost)| *cost != 0).count().min(token_limit.div_ceil(2));
    let mut remaining = token_limit.saturating_sub(visible.saturating_sub(1));
    for (position, (index, cost)) in order.into_iter().enumerate() {
        budgets[index] = cost.min(remaining / (costs.len() - position));
        remaining -= budgets[index];
    }
    let (mut offset, total) = source_lines.unwrap_or_else(|| (0, code_mode_text_content(&items).lines().count()));
    let mut seen_text = false;
    let mut omitted = false;
    let mut omitted_lines: Vec<(usize, usize)> = Vec::new();
    let projected = items.into_iter().enumerate().filter_map(|(index, item)| {
        let FunctionCallOutputContentItem::InputText { text } = item else { return Some(item) };
        offset += usize::from(seen_text);
        let (projected, gap) = truncate_code_mode_text(
            &text, budgets[index], budgets[index], offset, total,
            attribution(index),
        );
        omitted |= projected != text;
        omitted_lines.extend(gap);
        offset += text.bytes().filter(|byte| *byte == b'\n').count();
        seen_text = true;
        (!projected.is_empty()).then_some(FunctionCallOutputContentItem::InputText { text: projected })
    }).collect();
    (projected, omitted, omitted_lines)
}

fn truncate_code_mode_failure<'a>(
    mut items: Vec<FunctionCallOutputContentItem>,
    error_index: usize,
    token_limit: usize,
    source_lines: Option<(usize, usize)>,
    attribution: impl Fn(usize) -> Option<&'a NativeOutputAttribution>,
) -> (
    Vec<FunctionCallOutputContentItem>,
    bool,
    Vec<(usize, usize)>,
) {
    let FunctionCallOutputContentItem::InputText { text: error_text } = items.remove(error_index)
    else {
        unreachable!("the caller identifies a script-error text item")
    };
    let error_tokens = codex_utils_output_truncation::model_token_count_capped(&error_text, token_limit);
    let diagnostic_first = error_index == 0;
    let other_text = code_mode_text_content(&items);
    let (offset, total) =
        source_lines.unwrap_or((0, error_text.lines().count() + other_text.lines().count()));
    let error_offset = if diagnostic_first {
        offset
    } else {
        offset + other_text.bytes().filter(|byte| *byte == b'\n').count()
            + usize::from(!items.is_empty())
    };
    let other_offset = if diagnostic_first {
        offset + error_text.bytes().filter(|byte| *byte == b'\n').count()
            + usize::from(!items.is_empty())
    } else {
        offset
    };
    let reserved_error_tokens = error_tokens.min(token_limit);
    let other_policy = TruncationPolicy::Tokens(token_limit.saturating_sub(reserved_error_tokens)
        .saturating_sub(usize::from(reserved_error_tokens > 0)));
    let (mut projected, mut omitted, other_gaps) = truncate_code_mode_text_items(
        items,
        other_policy.token_budget(),
        source_lines.map(|_| (other_offset, total)),
        |index| attribution(index + usize::from(index >= error_index)),
    );
    let mut omitted_lines = Vec::new();
    let error_text = if error_tokens <= reserved_error_tokens {
        error_text
    } else {
        omitted = true;
        let (text, gap) = codex_utils_output_truncation::truncate_model_text_at_lines_with_recovery(
            &error_text,
            reserved_error_tokens,
            error_offset,
            total,
            None,
        );
        omitted_lines.extend(gap);
        text
    };
    if diagnostic_first {
        omitted_lines.extend(other_gaps);
    } else {
        omitted_lines.splice(..0, other_gaps);
    }
    if !error_text.is_empty() {
        let index = if diagnostic_first { 0 } else { projected.len() };
        projected.insert(index, FunctionCallOutputContentItem::InputText { text: error_text });
    }
    (projected, omitted, omitted_lines)
}
