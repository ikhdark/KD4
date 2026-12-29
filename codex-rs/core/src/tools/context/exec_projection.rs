//! The display text of a command chunk at a token limit.

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::shell_output_summary::ShellOutputSummary;
use crate::tools::shell_output_summary::ShellOutputSummaryOptions;
use crate::tools::shell_output_summary::summarize_shell_output_with_source;
use codex_utils_output_truncation::OutputLimitResolution;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::formatted_truncate_text;
use codex_utils_output_truncation::formatted_truncate_text_with_line_markers;
use codex_utils_output_truncation::formatted_truncate_text_with_output_limit;
use codex_utils_output_truncation::resolve_projected_output_limits;

use super::ExecCommandToolOutput;
use super::ToolOutput;

pub(super) const QUIET_SUCCESS_SUMMARY: &str =
    "Command completed successfully (exit code 0); output retained for recovery.";

impl ExecCommandToolOutput {
    // A terminal poll can contain only the last chunk. Neither projection
    // may summarize previously delivered cumulative streams in that case.
    pub(super) fn exact_projection_streams(&self) -> Option<(&str, &str)> {
        let snapshot = self.process_output.as_ref()?;
        if !self.process_exited
            || !snapshot.streams_are_exact
            || !snapshot.aggregated_output_is_exact
            || snapshot.aggregated_output != self.raw_output
        {
            return None;
        }
        Some((
            std::str::from_utf8(&snapshot.stdout).ok()?,
            std::str::from_utf8(&snapshot.stderr).ok()?,
        ))
    }

    pub(super) fn requested_model_output_tokens(&self) -> Option<usize> {
        self.max_output_tokens.or_else(|| {
            self.hook_command
                .as_deref()
                .and_then(crate::tools::shell_output_summary::source_read_output_budget)
        })
    }

    /// `hard_limit_cap` bounds the projection for a consumer whose own output
    /// ceiling is below the command ceiling.
    fn model_output_limits(
        &self,
        raw_output: &str,
        hard_limit_cap: Option<usize>,
    ) -> OutputLimitResolution {
        let outcome = self.outcome_for_logging().for_output_limit();
        let hard_limit = self.truncation_policy.token_budget().min(super::direct_limit::COMMAND_RESULT_TOKEN_CEILING);
        resolve_projected_output_limits(
            self.requested_model_output_tokens(),
            outcome,
            self.diagnostic_class(raw_output),
            hard_limit_cap.map_or(hard_limit, |cap| hard_limit.min(cap)),
        )
    }

    pub(super) fn model_output_max_tokens(&self) -> usize {
        let raw = String::from_utf8_lossy(&self.raw_output);
        self.model_output_limits(raw.as_ref(), None).applied_limit
    }

    pub(crate) fn truncated_output(&self, max_tokens: usize) -> String {
        let text = String::from_utf8_lossy(&self.raw_output).to_string();
        formatted_truncate_text(&text, TruncationPolicy::Tokens(max_tokens))
    }

    fn summarized_output(
        &self,
        raw_output: &str,
        token_limit: usize,
    ) -> Option<ShellOutputSummary> {
        // A maximum output budget is not a target for successful validation.
        // Compact only terminal validation with recoverable raw bytes; the
        // authoritative streams and execution-evidence parser stay unchanged.
        let compact_validation = self.process_id.is_none()
            && self.process_exited
            && self.exit_code == Some(0)
            && self.is_check()
            && self.raw_output_artifact.as_ref().is_some_and(|artifact| {
                artifact.model_projection().0.is_some()
                    && artifact
                        .retained_bytes()
                        .is_some_and(|bytes| bytes >= raw_output.len() as u64)
            });
        if !compact_validation && codex_utils_string::approx_token_count(raw_output) <= token_limit
        {
            return None;
        }
        match (self.process_id, self.exit_code) {
            (None, Some(exit_code)) => summarize_shell_output_with_source(
                raw_output,
                exit_code,
                false,
                ShellOutputSummaryOptions {
                    applied_token_limit: Some(token_limit),
                    command_text: self.hook_command.as_deref(),
                    is_check: self.is_check(),
                },
                self.exact_projection_streams(),
            ),
            _ => None,
        }
    }

    pub(super) fn projected_model_output(
        &self,
        raw_output: &str,
        hard_limit_cap: Option<usize>,
    ) -> ProjectedModelOutput {
        self.projected_model_output_at_limit(
            raw_output,
            self.model_output_limits(raw_output, hard_limit_cap),
        )
    }

    pub(super) fn projected_model_output_at_limit(
        &self,
        raw_output: &str,
        limits: OutputLimitResolution,
    ) -> ProjectedModelOutput {
        if self.quiet_success_applied() {
            return ProjectedModelOutput {
                displayed_source_bytes: Some(0),
                represented_producer_bytes: Some(0),
                text: if codex_utils_string::approx_token_count(QUIET_SUCCESS_SUMMARY) <= limits.applied_limit {
                    QUIET_SUCCESS_SUMMARY.to_string()
                } else {
                    String::new()
                },
                reduced: self
                    .raw_output_artifact
                    .as_ref()
                    .and_then(RawOutputArtifact::retained_bytes)
                    .is_some_and(|bytes| bytes > 0),
                omitted_lines: Vec::new(),
            };
        }
        let original_output = raw_output;
        let source_bytes = raw_output.len() as u64;
        // Recovery selectors address retained bytes, not normalized presentation.
        let summarized = self.summarized_output(raw_output, limits.applied_limit);
        // Normalize only the model projection; canonical artifacts retain exact bytes.
        let normalized;
        let raw_output = if raw_output.contains("\r\n") {
            normalized = raw_output.replace("\r\n", "\n");
            normalized.as_str()
        } else {
            raw_output
        };
        let artifact_has_more_bytes = self
            .raw_output_artifact
            .as_ref()
            .and_then(RawOutputArtifact::retained_bytes)
            .is_some_and(|bytes| bytes > source_bytes);
        let (truncated, mut omitted_lines, mut spans, has_line_markers) = match summarized.as_ref() {
            // These coordinates are chunk-relative. The output owner translates
            // them before exposing a cumulative artifact recovery selector.
            None => {
                let marked = formatted_truncate_text_with_line_markers(raw_output, limits);
                (marked.output, marked.omitted_lines, marked.displayed_source_spans, marked.has_line_markers)
            }
            Some(summary) => {
                // Ranked excerpts intentionally offer the omitted diagnostic
                // group, not the unselected head, as targeted recovery.
                let omitted = if summary.is_ranked_excerpt {
                    summary.first_omitted_diagnostic_group.or_else(|| {
                        self.raw_output_artifact
                            .as_ref()
                            .filter(|artifact| artifact.is_plain_command_log())
                            .and(summary.first_omitted_line_range)
                    })
                } else {
                    summary.first_omitted_line_range
                };
                (
                    formatted_truncate_text_with_output_limit(&summary.text, limits),
                    omitted.into_iter().collect(),
                    None,
                    summary.is_ranked_excerpt,
                )
            }
        };
        let was_truncated = truncated.was_truncated;
        let mut projected_text = truncated.text;
        if summarized.is_some()
            && !was_truncated
            && let Some(original_tokens) = self.original_token_count
        {
            let marker =
                format!("Warning: output summarized from approximately {original_tokens} tokens");
            let candidate = format!("{marker}\n{projected_text}");
            // The summary already identifies itself. An optional notice must not
            // displace useful output that fits the caller's budget.
            if codex_utils_string::approx_token_count(&candidate) <= limits.applied_limit {
                projected_text = candidate;
            }
        }
        // Inline line markers count from this chunk, while the artifact id
        // addresses the cumulative output. Say so rather than invite a lines read.
        if has_line_markers && !omitted_lines.is_empty()
            && let Some(start) = self
                .output_ranges
                .as_ref()
                .map(|ranges| ranges.range.start)
                .filter(|start| *start != 0)
        {
            let notice = format!(
                "[line numbers below are relative to this output chunk, which starts at byte {start} of the retained artifact; use the recovery recipe or byte selectors]\n"
            );
            let cost = codex_utils_string::approx_token_count(&notice);
            if cost + codex_utils_string::approx_token_count(&projected_text) <= limits.applied_limit {
                projected_text = notice + &projected_text;
            } else if cost < limits.applied_limit {
                let reduced = OutputLimitResolution { applied_limit: limits.applied_limit - cost, ..limits };
                let marked = formatted_truncate_text_with_line_markers(raw_output, reduced);
                projected_text = notice + &marked.output.text;
                spans = marked.displayed_source_spans;
                omitted_lines = marked.omitted_lines;
            } else {
                // Never expose ambiguous chunk-local coordinates by themselves.
                (projected_text, omitted_lines) = {
                    let (output, gaps) = codex_utils_output_truncation::formatted_truncate_text_with_recovery(raw_output, limits);
                    (output.text, gaps)
                };
                spans = None;
            }
        }
        let displayed_source_bytes = spans.map(|spans| {
            spans.into_iter().map(|(start, end)| end - start).sum::<usize>()
        });
        let represented_producer_bytes = spans.zip(displayed_source_bytes).map(|(spans, bytes)| {
            // Every selected normalized newline represents both bytes of its
            // original CRLF. Count at most once using disjoint source spans.
            let mut extra = 0;
            if source_bytes != raw_output.len() as u64 {
                for (index, (offset, _)) in original_output.match_indices("\r\n").enumerate()
                {
                    let normalized_newline = offset - index;
                    if spans.iter().any(|&(start, end)| (start..end).contains(&normalized_newline)) {
                        extra += 1;
                    }
                }
            }
            bytes + extra
        });
        ProjectedModelOutput {
            reduced: summarized.is_some()
                || was_truncated
                || self.collector_complete == Some(false)
                || self
                    .output_ranges
                    .as_ref()
                    .is_some_and(|ranges| ranges.gap.is_some())
                || (self.output_ranges.is_none()
                    && self.collector_complete != Some(true)
                    && !raw_output.is_empty()
                    && artifact_has_more_bytes),
            text: projected_text,
            displayed_source_bytes,
            represented_producer_bytes,
            omitted_lines,
        }
    }


    /// An empty terminal drain need not force another artifact read just to
    /// recover a small transcript already held by the process owner. Keep it
    /// separate from `output` and the per-pipe deltas, whose coordinates must
    /// never repeat previously consumed bytes. No I/O or new capture is needed.
    ///
    /// A receipt with recovered whole streams still displays only its last
    /// chunk. It carries the transcript at any size, like the streams.
    pub(super) fn retained_terminal_output(&self, token_limit: usize) -> Option<String> {
        if !self.process_exited || self.process_id.is_some() || self.quiet_success_applied() {
            return None;
        }
        // The replay of a finished command has no display of its own.
        let displays_start = match &self.output_ranges {
            Some(ranges) => ranges.range.start == 0,
            None => !self.raw_output.is_empty(),
        };
        let recovered = !displays_start
            && self.stream_chunks.is_some()
            && self.stream_ranges.as_ref().is_some_and(|ranges| ranges.iter().all(|range| range.start == 0));
        if !recovered && (self.output_ranges.is_none() || !self.raw_output.is_empty()) {
            return None;
        }
        let snapshot = self.process_output.as_ref()?;
        if snapshot.aggregated_output.is_empty()
            || (!recovered && snapshot.aggregated_output.len() > 4096)
        {
            return None;
        }
        let output = snapshot.transcript()?;
        (recovered || codex_utils_string::approx_token_count(&output) <= token_limit).then_some(output)
    }

}

pub(super) struct ProjectedModelOutput {
    pub(super) displayed_source_bytes: Option<usize>,
    pub(super) represented_producer_bytes: Option<usize>,
    pub(super) text: String,
    pub(super) reduced: bool,
    /// Producer-owned, chunk-relative recovery ranges. A ranked summary
    /// can name a diagnostic group instead of an arbitrary unselected run.
    pub(super) omitted_lines: Vec<(usize, usize)>,
}
