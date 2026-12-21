use crate::validation::ValidationClassification;
use crate::validation::classify_validation_script;
use std::fmt::Write as _;

mod compiler;
mod selection;
mod source_output;

use compiler::structured_compiler_summary_with_streams;
use selection::classify_line;
use selection::diagnostic_text;
pub use selection::find_ascii_case_bytes;
pub use selection::is_critical_output_line;
use selection::progress_line_key;
use selection::select_lines;
use selection::starts_with_ascii_case;
pub use source_output::ends_with_native_search;
pub use source_output::is_read_only_command;
use source_output::powershell_command_segments;
use source_output::rg_file_summary;
pub use source_output::source_read_output_budget;

const DEFAULT_SUMMARY_AFTER_BYTES: usize = 48 * 1024;
const DEFAULT_SUMMARY_AFTER_LINES: usize = 600;
const VALIDATION_SUCCESS_SUMMARY_AFTER_LINES: usize = 80;
const SUMMARY_MAX_BYTES: usize = 32 * 1024;
const SUMMARY_MAX_LINES: usize = 240;
// Reserve room for the retention counts and an explicit cap marker.
const SUMMARY_FOOTER_BYTES: usize = 128;
const SUMMARY_FOOTER_LINES: usize = 3;
/// A successful output this short exceeds its budget through long lines, not
/// many lines: keep every line and abbreviate the long ones instead of ranking
/// an excerpt that sends the model back to re-read the omitted lines.
const COMPLETE_SUCCESS_MAX_LINES: usize = 160;
/// Narrowest per-line excerpt used before whole lines are omitted.
const MIN_COMPLETE_LINE_BYTES: usize = 240;
pub const FOCUS_CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, Copy)]
pub struct ShellOutputSummaryOptions<'a> {
    pub enabled: bool,
    /// Summarize when output exceeds the actual projection budget, including
    /// outputs below the default large-output threshold.
    pub applied_token_limit: Option<usize>,
    /// Optional command text may classify output shape, such as validation/build
    /// output. Do not add extra plumbing just to carry this value.
    pub command_text: Option<&'a str>,
}


/// Model text plus recovery coordinates owned by the summary producer.
pub struct ShellOutputSummary {
    pub text: String,
    pub first_omitted_line_range: Option<(usize, usize)>,
    /// Prefer this over an unselected head when recovering a diagnostic excerpt.
    pub first_omitted_diagnostic_group: Option<(usize, usize)>,
    pub is_ranked_excerpt: bool,
    pub is_structured: bool,
}

pub fn summarize_shell_output_for_model_with_streams(
    output: &str,
    exit_code: i32,
    timed_out: bool,
    options: ShellOutputSummaryOptions<'_>,
    streams: Option<(&str, &str)>,
) -> Option<String> {
    summarize_shell_output_with_source(output, exit_code, timed_out, options, streams)
        .map(|summary| summary.text)
}

/// `streams` must be complete, producer-owned stdout/stderr for this output,
/// not a cumulative snapshot paired with a later polling chunk.
pub fn summarize_shell_output_with_source(
    output: &str,
    exit_code: i32,
    timed_out: bool,
    options: ShellOutputSummaryOptions<'_>,
    streams: Option<(&str, &str)>,
) -> Option<ShellOutputSummary> {
    if !options.enabled {
        return None;
    }
    let exceeds_token_budget = options
        .applied_token_limit
        .is_some_and(|limit| codex_utils_string::approx_token_count_exceeds(output, limit));
    // Below even the smaller success threshold, avoid parsing a command whose
    // output cannot need a summary. This is the common short-command path.
    if !exceeds_token_budget
        && output.len() <= DEFAULT_SUMMARY_AFTER_BYTES
        && output
            .lines()
            .take(VALIDATION_SUCCESS_SUMMARY_AFTER_LINES)
            .count()
            < VALIDATION_SUCCESS_SUMMARY_AFTER_LINES
    {
        return None;
    }
    let failed = timed_out || exit_code != 0;
    let validation = options.command_text.is_some_and(|command| {
        matches!(
            classify_validation_script(command),
            ValidationClassification::Validation { leaves, .. } if !leaves.is_empty()
        )
    });
    let summary_after_lines = if validation && !failed {
        VALIDATION_SUCCESS_SUMMARY_AFTER_LINES
    } else {
        DEFAULT_SUMMARY_AFTER_LINES
    };
    if !exceeds_token_budget
        && output.len() <= DEFAULT_SUMMARY_AFTER_BYTES
        && output.lines().take(summary_after_lines).count() < summary_after_lines
    {
        return None;
    }
    if options.command_text.is_some_and(|command| {
        is_read_only_command(command)
            || powershell_command_segments(command).is_some_and(|segments| {
                segments.into_iter().any(|segment| {
                    // A reader inside control flow keeps its block's closers, and
                    // its operand can be a loop variable that the read-only parser
                    // cannot bind in isolation. Neither changes what it prints.
                    let segment = segment
                        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '}' | ')'));
                    if source_read_output_budget(segment).is_some() {
                        return true;
                    }
                    let is_variable = |word: &str| {
                        word.strip_prefix('$').is_some_and(|name| {
                            !name.is_empty()
                                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        })
                    };
                    segment.split_whitespace().any(is_variable)
                        && source_read_output_budget(
                            &segment
                                .split_whitespace()
                                .map(|word| if is_variable(word) { "operand" } else { word })
                                .collect::<Vec<_>>()
                                .join(" "),
                        )
                        .is_some()
                })
            })
    }) {
        if let Some(command) = options.command_text
            && let Some(summary) = rg_file_summary(output, command, options.applied_token_limit)
        {
            return Some(summary);
        }
        // Preserve the requested source order and the existing truncation/raw
        // artifact recovery path instead of ranking code as diagnostic prose.
        // A later failing command does not make earlier source reads diagnostics.
        // Without per-segment output boundaries, keep the entire mixed stream.
        return None;
    }

    // Replace (never append to) the prose excerpt for recognized compiler JSON.
    // Raw output remains the canonical artifact owned by the caller.
    if let Some(summary) = structured_compiler_summary_with_streams(
        output,
        exit_code,
        timed_out,
        options.applied_token_limit,
        streams,
    ) {
        // Structured compiler summaries carry their own recovery selectors.
        return Some(ShellOutputSummary {
            text: summary,
            first_omitted_line_range: None,
            first_omitted_diagnostic_group: None,
            is_ranked_excerpt: false,
            is_structured: true,
        });
    }

    // A successful command with no diagnostic line has nothing to rank, so the
    // head/warning/tail policy degenerates to positional truncation that drops
    // the middle of a flat list. A summary also reads as complete in a way a
    // truncation notice does not. Leave those to ordinary truncation, which
    // retains the artifact and reports exactly what it withheld. This holds
    // when the output exceeds the caller's token budget as well: the budget is
    // still enforced by that truncation, and a ranked excerpt of source or
    // listing text only sends the model back to re-read what it withheld.
    if !failed
        && !validation
        && !output.lines().any(|line| {
            // Unknown successful scripts often print source signatures or
            // inventory fields containing these words. Require a diagnostic
            // label, not an incidental occurrence inside source evidence.
            let visible = diagnostic_text(line);
            let line = visible.trim_start();
            [
                "error:", "error[", "warning:", "warning[", "fatal:", "npm err!",
            ]
            .iter()
            .any(|prefix| starts_with_ascii_case(line, prefix))
        })
    {
        return None;
    }

    let line_count = output.lines().count();
    let selection = select_lines(output, line_count, failed, validation);
    let selection_policy = if validation {
        "source-ordered failure-focused lines, final status lines, tail"
    } else if failed {
        "source-ordered failure-focused lines, tail"
    } else {
        "source-ordered head, warning/error lines, tail"
    };

    let mut builder = SummaryBuilder::new();
    builder.push_line(SUMMARY_HEADING);
    builder.push_line(format!("- original_lines: {line_count}"));
    builder.push_line(format!("- original_bytes: {}", output.len()));
    builder.push_line(format!("- exit_code: {exit_code}"));
    if timed_out {
        builder.push_line("- timed_out: true");
    }
    builder.push_line(format!("- selection_policy: {selection_policy}"));
    if selection.collapsed_progress_lines > 0 {
        builder.push_line(format!(
            "- collapsed_progress_lines: {} (latest sample retained; raw output unchanged)",
            selection.collapsed_progress_lines
        ));
    }
    let first_omitted_diagnostic_group = selection.first_omitted_group.map(|index| {
        (
            index.saturating_sub(FOCUS_CONTEXT_LINES) + 1,
            (index + FOCUS_CONTEXT_LINES + 1).min(line_count),
        )
    });
    if selection.omitted_groups > 0 {
        let qualifier = if selection.groups_overflowed {
            " (group inventory also capped)"
        } else {
            ""
        };
        // Name the first omitted group so recovery can start at a diagnostic
        // instead of at whatever line the summary happens to skip first.
        let first = first_omitted_diagnostic_group
            .map(|(start, end)| format!("; {FIRST_OMITTED_GROUP_LABEL} {start}-{end}"))
            .unwrap_or_default();
        builder.push_line(format!("- omitted_diagnostic_groups: at least {} (selection-stage lower bound{qualifier}){first}; final fitting may omit additional diagnostics. To read an omitted group, select its line range (numbers at left) or search the retained artifact with read_tool_output instead of reading it whole", selection.omitted_groups));
    }
    builder.push_line("");
    builder.push_line(SELECTED_LINES_HEADING);

    // Candidate quotas reserve space for actionable and final regions before
    // rendering. Emit the selected lines in source order so a diagnostic stays
    // attached to the context that explains it.
    // Borrow only the bounded selection; never copy oversized source lines.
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
    let diagnostic_indexes = selected
        .iter()
        .filter_map(|(index, line)| {
            let kind = classify_line(line);
            (kind.critical || kind.advisory || kind.status).then_some(*index)
        })
        .collect::<Vec<_>>();
    let mut removal_order = selected
        .iter()
        .map(|(index, line)| {
            let kind = classify_line(line);
            let priority = if kind.status {
                4
            } else if kind.critical || kind.advisory {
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
        let diagnostic_indexes = selected
            .iter()
            .filter_map(|(index, line)| {
                let kind = classify_line(line);
                (kind.critical || kind.advisory || kind.status).then_some(*index)
            })
            .collect::<Vec<_>>();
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

const SUMMARY_HEADING: &str = "Shell output summary:";
const FIRST_OMITTED_GROUP_LABEL: &str = "first omitted group at lines";
const SELECTED_LINES_HEADING: &str = "Selected output lines:";
const SUMMARY_CAPPED: &str = "[summary capped]";

fn omitted_lines_marker(count: usize) -> String {
    format!("... [{count} lines omitted]")
}

fn render_selected_lines(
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
            let kind = classify_line(line);
            if kind.critical || kind.advisory || kind.status {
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

// The selector retains at most 64 diagnostic groups and a fixed number of
// indexes, regardless of log length. Text is borrowed from the captured output.
const MAX_DIAGNOSTIC_GROUPS: usize = 64;

#[derive(Clone)]
struct SummaryBuilder {
    text: String,
    lines: usize,
    capped: bool,
}

impl SummaryBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            lines: 0,
            capped: false,
        }
    }

    fn push_line(&mut self, line: impl AsRef<str>) -> bool {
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

fn summarize_oversized_line(line: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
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



