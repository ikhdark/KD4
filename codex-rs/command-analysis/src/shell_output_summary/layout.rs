//! Owns the text layout of a line summary within its limits.

use std::fmt::Write as _;

use super::SUMMARY_MAX_BYTES;
use super::SUMMARY_MAX_LINES;
use super::ShellOutputSummary;
use super::selection::classify_line;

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
