//! Whether and how a shell output is summarized.

use crate::validation::ValidationClassification;
use crate::validation::classify_validation_script;

mod ascii_case;
mod compiler;
mod layout;
mod selection;
mod source_output;

use compiler::structured_compiler_summary_with_streams;
use selection::classify_line;
use selection::diagnostic_text;
pub use crate::shell_output_summary::ascii_case::find_ascii_case_bytes;
pub use selection::is_critical_output_line;
use selection::select_lines;
use crate::shell_output_summary::ascii_case::starts_with_ascii_case;
pub use source_output::ends_with_native_search;
pub use source_output::is_read_only_command;
use source_output::powershell_command_segments;
use source_output::rg_file_summary;
pub use source_output::source_read_output_budget;
use layout::FIRST_OMITTED_GROUP_LABEL;
use layout::SELECTED_LINES_HEADING;
use layout::SUMMARY_HEADING;
use layout::SummaryBuilder;
use layout::summarize_oversized_line;
use layout::fit_selected_lines;

const DEFAULT_SUMMARY_AFTER_BYTES: usize = 48 * 1024;
const DEFAULT_SUMMARY_AFTER_LINES: usize = 600;
const VALIDATION_SUCCESS_SUMMARY_AFTER_LINES: usize = 80;
const SUMMARY_MAX_BYTES: usize = 32 * 1024;
const SUMMARY_MAX_LINES: usize = 240;
/// A successful output this short exceeds its budget through long lines, not
/// many lines: keep every line and abbreviate the long ones instead of ranking
/// an excerpt that sends the model back to re-read the omitted lines.
const COMPLETE_SUCCESS_MAX_LINES: usize = 160;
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
    fit_selected_lines(
        output,
        options,
        failed,
        validation,
        line_count,
        selection,
        builder,
        first_omitted_diagnostic_group,
    )
}

fn selected_diagnostic_indexes(selected: &[(usize, &str)]) -> Vec<usize> {
    selected
        .iter()
        .filter_map(|(index, line)| classify_line(line).is_diagnostic().then_some(*index))
        .collect()
}

// The selector retains at most 64 diagnostic groups and a fixed number of
// indexes, regardless of log length. Text is borrowed from the captured output.
const MAX_DIAGNOSTIC_GROUPS: usize = 64;
