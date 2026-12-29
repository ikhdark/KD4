//! Owns command capture, recovery selectors and eligibility for quiet presentation.

use crate::tools::command_output_artifact::RawOutputArtifact;
use codex_tools::ToolOutputOutcome;
use serde_json::Value as JsonValue;

use super::ExecCommandToolOutput;
use super::ToolOutput;

pub(super) use codex_code_mode::command_outcome::RecoveryScope;

impl ExecCommandToolOutput {
    pub(crate) fn output_drained(&self) -> Option<bool> {
        match (self.process_output.as_ref(), self.session_capabilities) {
            (Some(snapshot), Some(capabilities)) => {
                Some(snapshot.output_closed || capabilities.output_drained)
            }
            (Some(snapshot), None) => Some(snapshot.output_closed),
            (None, Some(capabilities)) => Some(capabilities.output_drained),
            (None, None) => None,
        }
    }

    /// Project the closed owner snapshot, not the previously consumed pipe deltas.
    /// No change to acknowledgement, the display cursor, or durable result recovery.
    pub(crate) fn recover_terminal_streams(&mut self) {
        if !self.process_exited || self.process_id.is_some() {
            return;
        }
        let Some(snapshot) = self.process_output.as_ref().filter(|snapshot| snapshot.output_closed) else {
            return;
        };
        let ranges = [0..snapshot.stdout.len() as u64, 0..snapshot.stderr.len() as u64];
        if let Some(chunks) = snapshot.stream_chunks(Some(&ranges)) {
            self.stream_chunks = Some(chunks);
            self.stream_ranges = Some(ranges);
        }
    }

    pub(crate) fn withhold_unacknowledged_output(&mut self) {
        self.raw_output.clear();
        self.output_ranges = None;
        self.collector_complete = None;
        self.stream_ranges = None;
        self.stream_chunks = None;
        self.original_token_count = Some(0);
    }

    fn quiet_success_candidate(&self) -> bool {
        self.quiet_on_success
            && self.collected_command_passed() == Some(true)
            && self.process_output.as_ref().is_some_and(|snapshot| snapshot.output_closed)
    }

    pub(super) fn quiet_success_applied(&self) -> bool {
        self.quiet_success_candidate()
            && self.raw_output_artifact.as_ref().is_some_and(|artifact| {
                // The command log owns the whole process. A separately saved
                // poll is not a substitute for its closed, exact snapshot.
                artifact.capture_finalized_complete()
                    && !artifact.retention_limit_hit()
                    && (artifact.is_plain_command_log()
                        || self.process_output.as_ref().is_some_and(|snapshot| {
                            snapshot.streams_are_exact
                                && snapshot.aggregated_output_is_exact
                                && artifact.retained_bytes() == Some(snapshot.aggregated_output.len() as u64)
                        }))
            })
    }

    pub(super) fn missing_output_selectors(
        &self,
        raw_output: &str,
        output: &str,
        omitted_lines: &[(usize, usize)],
        artifact_bytes: Option<u64>,
    ) -> Vec<JsonValue> {
        if omitted_lines.is_empty() {
            return self
                .missing_output_selector(raw_output, output, None, artifact_bytes)
                .into_iter()
                .collect();
        }
        let mut selectors = Vec::new();
        for &lines in omitted_lines {
            if let Some(selector) = self.missing_output_selector(
                raw_output, output, Some(lines), artifact_bytes,
            ) && !selectors.contains(&selector)
            {
                selectors.push(selector);
            }
        }
        selectors
    }

    fn live_log_bound(artifact: &RawOutputArtifact) -> Option<u64> {
        (artifact.is_plain_command_log()
            && matches!(artifact, RawOutputArtifact::Stored { finalized: false, .. }))
            .then_some(crate::tools::command_output_artifact::MAX_COMMAND_LOG_BYTES)
    }

    pub(super) fn recovery_scope(&self, selectors: &[JsonValue]) -> Option<RecoveryScope> {
        let artifact = self.raw_output_artifact.as_ref()?;
        let [selector] = selectors else {
            return (!selectors.is_empty()).then_some(RecoveryScope::DisplayGaps);
        };
        if selector["kind"] == "bytes"
            && selector["start"].as_u64() == Some(0)
            && selector["end"].as_u64() == Self::live_log_bound(artifact).or(artifact.retained_bytes())
        {
            return Some(if artifact.is_plain_command_log() {
                RecoveryScope::RetainedCommandLog
            } else {
                RecoveryScope::RetainedArtifactMayOverlapDisplay
            });
        }
        if self.output_ranges.as_ref().is_some_and(|ranges| ranges.gap.is_some())
            && selector["kind"] == "bytes"
        {
            return Some(RecoveryScope::CollectorScopeMayOverlapDisplay);
        }
        Some(RecoveryScope::DisplayGaps)
    }

    pub(super) fn missing_output_selector(
        &self,
        raw_output: &str,
        output: &str,
        omitted_lines: Option<(usize, usize)>,
        artifact_bytes: Option<u64>,
    ) -> Option<JsonValue> {
        let retained = artifact_bytes?;
        if self.quiet_success_applied() {
            return (retained > 0)
                .then(|| serde_json::json!({"kind":"bytes", "start":0, "end":retained}));
        }
        let source = std::str::from_utf8(&self.raw_output).ok();
        let Some(artifact) = self.raw_output_artifact.as_ref().filter(|a| a.is_plain_command_log()) else {
            let bound = self
                .raw_output_artifact
                .as_ref()
                .and_then(RawOutputArtifact::recovery_selector_bound)
                .map_or(retained, |bound| bound.max(retained));
            return self.mapped_output_selector(source, omitted_lines, Some(retained), bound);
        };

        // The writer can lag this poll. Readers wait for finalization, so
        // address the collector's bytes up to the log ceiling, not the old
        // prefix. A live final line can still grow; use bytes, not line IDs.
        let intact = matches!(artifact, RawOutputArtifact::Stored { truncated: false, .. });
        let live_bound = Self::live_log_bound(artifact);
        let bound = live_bound.unwrap_or(retained);
        if omitted_lines.is_some()
            && source.is_some()
            && let Some(ranges) = &self.output_ranges
            && ranges.range.end <= bound
            && (intact || (ranges.range == (0..retained) && ranges.gap.is_none()))
            && let Some(selector) = self.mapped_output_selector(
                source, omitted_lines, live_bound.is_none().then_some(retained), bound,
            )
        {
            return Some(selector);
        }
        // The projection normalizes CRLF; that alone omits nothing.
        let differs = if raw_output.contains("\r\n") {
            raw_output.replace("\r\n", "\n") != output
        } else {
            raw_output != output
        };
        if !differs
            && intact
            && source.is_some()
            && let Some(gap) = self.output_ranges.as_ref().and_then(|ranges| ranges.gap.as_ref())
            && gap.end <= bound
        {
            return Some(serde_json::json!({"kind":"bytes","start":gap.start,"end":gap.end}));
        }
        // Keep the cumulative route for empty drains and unmappable views.
        // The command-log reader clips this upper bound to finalized EOF.
        // The current retained length can exclude the entire pending poll.
        (bound > 0
            && (differs
                || source.is_none()
                || retained > self.raw_output.len() as u64
                || self.output_ranges.as_ref().is_some_and(|r| r.gap.is_some())))
            .then(|| serde_json::json!({"kind":"bytes","start":0,"end":bound}))
    }

    fn mapped_output_selector(
        &self,
        source: Option<&str>,
        omitted_lines: Option<(usize, usize)>,
        whole_bytes: Option<u64>,
        bound: u64,
    ) -> Option<JsonValue> {
        if self.raw_output.is_empty() {
            return None;
        }
        let bytes_selector = |start: u64, end: u64| {
            // Describe the whole known gap. The recovery reader owns payload
            // limits and continuation; clipping here loses its remaining scope.
            let end = end.min(bound);
            (start < end).then(|| serde_json::json!({"kind":"bytes", "start":start, "end":end}))
        };
        if let Some(ranges) = &self.output_ranges {
            if let Some(gap) = &ranges.gap {
                // After display reduction the formatted lines no longer map
                // exactly onto producer offsets across the collector seam.
                return if omitted_lines.is_some() {
                    bytes_selector(ranges.range.start.min(gap.start), ranges.range.end.max(gap.end))
                } else {
                    bytes_selector(gap.start, gap.end)
                };
            }
            // A byte map is valid only for the exact chunk, excluding harness
            // notices and lossy UTF-8 decoding. Never guess from artifact length.
            if ranges.range.end.checked_sub(ranges.range.start)
                != Some(self.raw_output.len() as u64)
            {
                return None;
            }
            let Some(raw_output) = source else {
                return bytes_selector(ranges.range.start, ranges.range.end);
            };
            let (start_line, end_line) = omitted_lines?;
            if ranges.range.start == 0 && Some(ranges.range.end) == whole_bytes {
                return Some(
                    serde_json::json!({"kind":"lines", "start":start_line, "end":end_line}),
                );
            }
            let mut start = 0usize;
            let mut end = 0usize;
            for (index, line) in raw_output.split_inclusive('\n').enumerate() {
                if index + 1 < start_line {
                    start += line.len();
                }
                if index < end_line {
                    end += line.len();
                } else {
                    break;
                }
            }
            return bytes_selector(
                ranges.range.start.checked_add(start as u64)?,
                ranges.range.start.checked_add(end as u64)?,
            );
        }
        // Matching lengths do not prove identity, especially for synthetic
        // notices. Unknown coordinates must not become guessed prefix reads.
        None
    }

    /// The streaming spill threshold is independent of the caller's display
    /// budget. Retain a reduced chunk on demand without replacing a live
    /// process's cumulative writer or making fully inline output hit disk.
    pub(crate) async fn prepare_recovery_artifact(
        &mut self,
        codex_home: &std::path::Path,
        thread_id: &str,
    ) {
        let failed_terminal = self.outcome_for_logging() == ToolOutputOutcome::Failure
            && self.process_exited && self.process_id.is_none();
        if self.process_id.is_some() {
            self.raw_output_artifact.get_or_insert_with(|| RawOutputArtifact::pending(codex_home, thread_id));
        }
        if (failed_terminal || self.quiet_success_candidate())
            && self
                .raw_output_artifact
                .as_ref()
                .is_none_or(|artifact| {
                    artifact.is_pending() || matches!(artifact, RawOutputArtifact::Empty)
                })
        {
            // A terminal poll may have no new bytes. Retain the complete owning
            // snapshot, not just that poll's suffix, before hiding any output.
            if let Some(snapshot) = &self.process_output
                && (failed_terminal || snapshot.streams_are_exact)
                && snapshot.aggregated_output_is_exact
                && snapshot.output_closed
            {
                self.raw_output_artifact = Some(
                    crate::tools::command_output_artifact::create_raw_output_artifact(
                        codex_home,
                        thread_id,
                        &snapshot.aggregated_output,
                    )
                    .await,
                );
            }
        }
        // A missing producer map can indicate decoded interleaving or harness
        // notices. Neither is a trustworthy byte source for a recovery log.
        if self.raw_output.is_empty()
            || self.output_ranges.as_ref().is_none_or(|ranges| ranges.gap.is_some())
            || self
                .raw_output_artifact
                .as_ref()
                .is_some_and(|artifact| !artifact.is_pending())
        {
            return;
        }
        // Failure receipts must never turn harness diagnostics into a complete
        // producer transcript. Unknown capture remains explicitly unavailable.
        if failed_terminal {
            self.raw_output_artifact.get_or_insert_with(|| RawOutputArtifact::pending(codex_home, thread_id));
            return;
        }
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        if std::str::from_utf8(&self.raw_output).is_err() || self
            .projected_model_output(
                raw_output.as_ref(),
                Some(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS),
            )
            .reduced
        {
            self.raw_output_artifact = Some(
                crate::tools::command_output_artifact::create_raw_output_artifact(
                    codex_home,
                    thread_id,
                    &self.raw_output,
                )
                .await,
            );
            // This artifact contains only this call's displayed source bytes.
            self.output_ranges = Some(crate::unified_exec::head_tail_buffer::OutputChunkRanges {
                range: 0..self.raw_output.len() as u64,
                gap: None,
            });
        }
    }
}
