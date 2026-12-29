//! Owns the text layout of a line summary within its limits.

use std::fmt::Write as _;

use super::SUMMARY_MAX_BYTES;
use super::SUMMARY_MAX_LINES;
use super::ShellOutputSummary;
use super::selection::classify_line;
use super::COMPLETE_SUCCESS_MAX_LINES;
use super::FOCUS_CONTEXT_LINES;
use super::ShellOutputSummaryOptions;
use super::selected_diagnostic_indexes;
use super::selection::progress_line_key;
use super::selection;

// Reserve room for the retention counts and an explicit cap marker.
pub(super) const SUMMARY_FOOTER_BYTES: usize = 128;

pub(super) const SUMMARY_FOOTER_LINES: usize = 3;

/// Narrowest per-line excerpt used before whole lines are omitted.
pub(super) const MIN_COMPLETE_LINE_BYTES: usize = 240;

pub(super) const SUMMARY_HEADING: &str = "Shell output summary:";

pub(super) const FIRST_OMITTED_GROUP_LABEL: &str = "first omitted group at lines";

pub(super) const SELECTED_LINES_HEADING: &str = "Selected output lines:";

const SUMMARY_CAPPED: &str = "[summary capped]";

pub(super) fn omitted_lines_marker(count: usize) -> String {
    format!("... [{count} lines omitted]")
}

pub(super) fn render_selected_lines(
    mut builder: SummaryBuilder,
    selected: &[(usize, &str)],
    line_budget: usize,
    line_count: usize,
    collapse_adjacent: bool,
    first_omitted_diagnostic_group: Option<(usize, usize)>,
) -> Option<ShellOutputSummary> {
    let mut previous = None;
    let mut emitted_source_lines = 0;
    // A folded run of identical full lines represents every occurrence; an
    // abbreviated row leaves each covered source line eligible for recovery.
    let mut fully_displayed_lines = Vec::with_capacity(selected.len());
    let mut remaining = selected;
    while let Some((&(index, line), rest)) = remaining.split_first() {
        // Only collapse a consecutive run actually selected for display.
        // Never make separated occurrences or distinct diagnostic lines equal.
        let count = if collapse_adjacent && line.len() >= 24 {
            if classify_line(line).is_diagnostic() {
                1
            } else {
                let mut next = index + 1;
                let count = rest
                    .iter()
                    .take_while(|&&(candidate, value)| {
                        let same = candidate == next && value == line;
                        next += 1;
                        same
                    })
                    .count()
                    + 1;
                if count >= 3 { count } else { 1 }
            }
        } else {
            1
        };
        let before_gap = (builder.text.len(), builder.lines);
        if let Some(previous_index) = previous
            && index != previous_index + 1
            && !builder.push_line(omitted_lines_marker(index - previous_index - 1))
        {
            builder.text.truncate(before_gap.0);
            builder.lines = before_gap.1;
            break;
        }
        {
            let source_line = line;
            builder.capped |= source_line.len() > line_budget;
            let line = summarize_oversized_line(source_line, line_budget);
            let rendered = if count > 1 {
                format!("{:>5}: [×{count}, through line {}] {line}", index + 1, index + count)
            } else {
                format!("{:>5}: {line}", index + 1)
            };
            let before_row = builder.text.len() + usize::from(!builder.text.is_empty());
            if !builder.push_line(&rendered) {
                // A gap describes the next retained line. Keep the pair atomic
                // when the gap uses the last available byte or line slot.
                builder.text.truncate(before_gap.0);
                builder.lines = before_gap.1;
                break;
            }
            emitted_source_lines += count;
            if line.len() == source_line.len()
                && builder.text.len() == before_row + rendered.len()
            {
                fully_displayed_lines.extend(index + 1..=index + count);
            }
        }
        previous = Some(index + count - 1);
        remaining = &remaining[count..];
    }
    let text = builder.finish(emitted_source_lines, line_count)?;
    Some(ShellOutputSummary {
        text,
        first_omitted_line_range: codex_utils_output_truncation::first_omitted_line_range(
            line_count,
            fully_displayed_lines,
        ),
        first_omitted_diagnostic_group,
        is_ranked_excerpt: true,
        is_structured: false,
    })
}

#[derive(Clone)]
pub(super) struct SummaryBuilder {
    pub(super) text: String,
    pub(super) lines: usize,
    pub(super) capped: bool,
}

impl SummaryBuilder {
    pub(super) fn new() -> Self {
        Self {
            text: String::new(),
            lines: 0,
            capped: false,
        }
    }

    pub(super) fn push_line(&mut self, line: impl AsRef<str>) -> bool {
        if self.is_full() {
            self.capped = true;
            return false;
        }

        let line = line.as_ref();
        let separator_bytes = usize::from(!self.text.is_empty());
        let remaining = SUMMARY_MAX_BYTES
            .saturating_sub(SUMMARY_FOOTER_BYTES)
            .saturating_sub(self.text.len())
            .saturating_sub(separator_bytes);
        if remaining == 0 {
            self.capped = true;
            return false;
        }
        let rendered = if line.len() > remaining {
            self.capped = true;
            summarize_oversized_line(line, remaining)
        } else {
            std::borrow::Cow::Borrowed(line)
        };

        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(&rendered);
        self.lines += 1;
        true
    }

    fn is_full(&self) -> bool {
        self.lines >= SUMMARY_MAX_LINES - SUMMARY_FOOTER_LINES
            || self.text.len() >= SUMMARY_MAX_BYTES - SUMMARY_FOOTER_BYTES
    }

    fn finish(mut self, emitted_source_lines: usize, original_lines: usize) -> Option<String> {
        if self.text.trim().is_empty() {
            return None;
        }
        let _ = write!(
            self.text,
            "\n- emitted_source_lines: {emitted_source_lines}\n- omitted_source_lines: {}",
            original_lines.saturating_sub(emitted_source_lines),
        );
        if self.capped && !self.text.ends_with(SUMMARY_CAPPED) {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(SUMMARY_CAPPED);
        }
        Some(self.text)
    }
}

pub(super) fn summarize_oversized_line(line: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
    const MARKER: &str = " ... [line truncated] ... ";
    if line.len() <= max_bytes {
        return std::borrow::Cow::Borrowed(line);
    }
    if max_bytes <= MARKER.len() {
        return std::borrow::Cow::Borrowed(&line[..line.floor_char_boundary(max_bytes)]);
    }

    let payload_bytes = max_bytes - MARKER.len();
    let head_bytes = payload_bytes / 2;
    let tail_bytes = payload_bytes - head_bytes;
    let head = &line[..line.floor_char_boundary(head_bytes)];
    let tail_start = line.ceil_char_boundary(line.len().saturating_sub(tail_bytes));
    let tail = &line[tail_start..];
    std::borrow::Cow::Owned(format!("{head}{MARKER}{tail}"))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fit_selected_lines(
    output: &str,
    options: ShellOutputSummaryOptions<'_>,
    failed: bool,
    validation: bool,
    line_count: usize,
    selection: selection::LineSelection,
    mut builder: SummaryBuilder,
    first_omitted_diagnostic_group: Option<(usize, usize)>,
) -> Option<ShellOutputSummary> {
    let first_diagnosis = &selection.first_diagnosis;
    let mut lines = output.lines();
    let mut next_index = 0;
    let mut selected = selection
        .indexes
        .iter()
        .filter_map(|&index| {
            let line = lines.nth(index - next_index)?;
            next_index = index + 1;
            Some((index, line))
        })
        .collect::<Vec<_>>();
    // Fit source lines AND their gap markers before source-order rendering.
    // Otherwise early progress samples can exhaust the line ceiling and hide
    // the final status even though selection explicitly retained it.
    let available_lines =
        (SUMMARY_MAX_LINES - SUMMARY_FOOTER_LINES).saturating_sub(builder.lines);
    let diagnostic_indexes = selected_diagnostic_indexes(&selected, first_diagnosis);
    let mut removal_order = selected
        .iter()
        .map(|(index, line)| {
            let kind = classify_line(line);
            let priority = if kind.status {
                4
            } else if kind.critical || kind.advisory || first_diagnosis.contains(index) {
                3
            } else if progress_line_key(line).is_some() {
                0
            } else if diagnostic_indexes
                .iter()
                .any(|diagnostic| index.abs_diff(*diagnostic) <= FOCUS_CONTEXT_LINES)
            {
                2
            } else {
                1
            };
            (priority, *index)
        })
        .collect::<Vec<_>>();
    removal_order.sort_unstable();
    for (_, remove) in removal_order {
        let gap_lines = selected
            .windows(2)
            .filter(|pair| pair[1].0 != pair[0].0 + 1)
            .count();
        if selected.len() + gap_lines <= available_lines {
            break;
        }
        selected.retain(|(index, _)| *index != remove);
        builder.capped = true;
    }
    if selected.is_empty() {
        return None;
    }
    let gap_bytes: usize = selected
        .windows(2)
        .filter(|pair| pair[1].0 != pair[0].0 + 1)
        .map(|pair| 1 + omitted_lines_marker(pair[1].0 - pair[0].0 - 1).len())
        .sum();
    let prefixes: usize = selected
        .iter()
        .map(|(index, _)| format!("{:>5}: ", index + 1).len())
        .sum();
    let available = SUMMARY_MAX_BYTES.saturating_sub(
        SUMMARY_FOOTER_BYTES + builder.text.len() + gap_bytes + prefixes + selected.len(),
    );
    let mut low = 0;
    let mut high = available;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if selected
            .iter()
            .map(|(_, line)| line.len().min(mid))
            .sum::<usize>()
            <= available
        {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let render = |selected: &[(usize, &str)], budget| {
        render_selected_lines(
            builder.clone(),
            selected,
            budget,
            line_count,
            false,
            first_omitted_diagnostic_group,
        )
    };
    let mut line_budget = low;
    let mut summary = render(&selected, line_budget)?;
    if let Some(limit) = options.applied_token_limit
        && codex_utils_string::approx_token_count_exceeds(&summary.text, limit)
    {
        if !(failed || validation) && line_count <= COMPLETE_SUCCESS_MAX_LINES {
            // Every line is selected; abbreviate the long ones further before
            // omitting any whole line.
            let fits = |budget| {
                render(&selected, budget).filter(
                    |rendered| !codex_utils_string::approx_token_count_exceeds(&rendered.text, limit),
                )
            };
            if let Some(minimum) = fits(MIN_COMPLETE_LINE_BYTES.min(line_budget)) {
                let mut low = MIN_COMPLETE_LINE_BYTES.min(line_budget);
                let mut high = line_budget;
                summary = minimum;
                while low < high {
                    let mid = low + (high - low).div_ceil(2);
                    match fits(mid) {
                        Some(rendered) => {
                            low = mid;
                            summary = rendered;
                        }
                        None => high = mid - 1,
                    }
                }
                return (summary.text.len() < output.len()).then_some(summary);
            }
        }
        // The byte ceiling does not honor a caller's smaller token budget (or
        // punctuation-dense diagnostics). Fit the entire selected summary so
        // downstream truncation cannot discard a middle diagnostic region.
        // Give diagnostic context priority over extra head/tail lines before
        // shortening diagnostics themselves. Every omission remains explicit.
        let diagnostic_indexes = selected_diagnostic_indexes(&selected, first_diagnosis);
        let (kept, mut pruned): (Vec<_>, Vec<_>) = std::mem::take(&mut selected)
            .into_iter()
            .partition(|(index, _)| {
                *index < FOCUS_CONTEXT_LINES
                    || *index >= line_count.saturating_sub(FOCUS_CONTEXT_LINES)
                    || diagnostic_indexes
                        .iter()
                        .any(|diagnostic| index.abs_diff(*diagnostic) <= FOCUS_CONTEXT_LINES)
            });
        selected = kept;
        summary = render(&selected, line_budget)?;
        if !codex_utils_string::approx_token_count_exceeds(&summary.text, limit) {
            // Pruning is coarse. Return the remaining budget to the pruned
            // lines, nearest the tail first, so an output slightly over the
            // budget does not collapse to its diagnostics alone.
            pruned.reverse();
            let mut low = 0;
            let mut high = pruned.len();
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                let mut candidate = selected.clone();
                candidate.extend_from_slice(&pruned[..mid]);
                candidate.sort_unstable_by_key(|(index, _)| *index);
                let rendered = render(&candidate, line_budget)?;
                if codex_utils_string::approx_token_count_exceeds(&rendered.text, limit) {
                    high = mid - 1;
                } else {
                    low = mid;
                    summary = rendered;
                }
            }
            return (summary.text.len() < output.len()).then_some(summary);
        }
        let minimum = render(&selected, 0)?;
        if codex_utils_string::approx_token_count_exceeds(&minimum.text, limit) {
            // Even metadata does not fit. Use ordinary truncation/recovery.
            return None;
        }
        let mut low = 0;
        let mut high = line_budget;
        summary = minimum;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let candidate = render(&selected, mid)?;
            if codex_utils_string::approx_token_count_exceeds(&candidate.text, limit) {
                high = mid - 1;
            } else {
                low = mid;
                summary = candidate;
            }
        }
        line_budget = low;
        // An empty line selection is less useful than ordinary truncation.
        if line_budget == 0 {
            return None;
        }
    } else if validation
        && line_budget >= 24
        && selected.windows(3).any(|run| {
            let (index, line) = run[0];
            line.len() >= 24 && run[1] == (index + 1, line) && run[2] == (index + 2, line)
        })
        && let Some(folded) = render_selected_lines(
            builder,
            &selected,
            line_budget,
            line_count,
            true,
            first_omitted_diagnostic_group,
        )
        && folded.text.len() < summary.text.len()
        && options.applied_token_limit.is_none_or(|limit| {
            !codex_utils_string::approx_token_count_exceeds(&folded.text, limit)
        })
    {
        // Fold after ordinary selection and budget fitting, never inside the
        // search that adds or removes selected diagnostic context.
        summary = folded;
    }
    (summary.text.len() < output.len()).then_some(summary)
}
