use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::shell_output_summary::ShellOutputSummary;
use crate::tools::shell_output_summary::ShellOutputSummaryOptions;
use crate::tools::shell_output_summary::summarize_shell_output_with_source;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolOutputProjectionRange;
use codex_utils_output_truncation::OutputLimitResolution;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::classify_diagnostic;
use codex_utils_output_truncation::formatted_truncate_text;
use codex_utils_output_truncation::formatted_truncate_text_with_line_markers;
use codex_utils_output_truncation::formatted_truncate_text_with_output_limit;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde_json::Value as JsonValue;

use super::ExecCommandToolOutput;
use super::QUIET_SUCCESS_SUMMARY;
use super::ToolOutput;
use super::windows_abnormal_exit_notice;

impl ExecCommandToolOutput {
    pub(super) fn projection_metadata_from_raw(&self, raw_output: &str) -> ToolOutputProjectionMetadata {
        let (raw_output_artifact_id, raw_output_artifact_bytes, raw_output_artifact_error) = self
            .raw_output_artifact
            .as_ref()
            .map_or((None, None, None), |artifact| {
                let (id, bytes, error) = artifact.model_projection();
                (id.map(|id| id.to_string()), bytes, error)
            });
        let raw_output_artifact_retention_limit_hit = self
            .raw_output_artifact
            .as_ref()
            .is_some_and(RawOutputArtifact::retention_limit_hit);
        let raw_output_artifact_retention_limit_reason = self
            .raw_output_artifact
            .as_ref()
            .and_then(RawOutputArtifact::retention_limit_reason);
        let outcome = self.outcome_for_logging();
        let mut fragments = vec![
            ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ProcessFinalStatus,
                format!(
                    "process final status: exit_code={:?}, session_id={:?}",
                    self.exit_code, self.process_id,
                ),
            )
            .with_id("process_status"),
        ];
        if let Some(repair_notice) = &self.repair_notice {
            fragments.push(
                ToolOutputProjectionFragment::new(
                    ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                    repair_notice.clone(),
                )
                .with_id("repair_notice"),
            );
        }
        if let Some(notice) = self.output_decoding_notice() {
            fragments.push(
                ToolOutputProjectionFragment::new(
                    ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                    notice.to_string(),
                )
                .with_id("output_decoding_notice"),
            );
        }
        let quiet_success = self.quiet_success_applied();
        let displayed_output = if quiet_success {
            QUIET_SUCCESS_SUMMARY
        } else {
            raw_output
        };
        let mut output_fragment = ToolOutputProjectionFragment::new(
            ToolOutputProjectionFragmentKind::ContextualSpillableText,
            displayed_output,
        )
        .with_id("output");
        if !quiet_success
            && self.process_id.is_none()
            && self.process_exited
            && let Some(exit_code) = self.exit_code
        {
            output_fragment.shell_output = Some(codex_tools::ShellOutputProjectionSource {
                exit_code,
                command_text: self.hook_command.clone(),
                streams: self.process_output.as_ref().and_then(|snapshot| {
                    if !snapshot.streams_are_exact
                        || !snapshot.aggregated_output_is_exact
                        || snapshot.aggregated_output != self.raw_output
                    {
                        return None;
                    }
                    Some((
                        std::str::from_utf8(&snapshot.stdout).ok()?.to_string(),
                        std::str::from_utf8(&snapshot.stderr).ok()?.to_string(),
                    ))
                }),
            });
            if self
                .validation
                .as_ref()
                .is_some_and(crate::validation::CommandValidation::is_validation)
                || exit_code != 0
            {
                output_fragment.kind =
                    ToolOutputProjectionFragmentKind::ValidationFailureOrFinalSummary;
            }
        }
        let deferred_summary = output_fragment.shell_output.is_some();
        fragments.push(output_fragment);
        ToolOutputProjectionMetadata {
            outcome,
            diagnostic_class: match classify_diagnostic(self.hook_command.as_deref(), raw_output) {
                codex_utils_output_truncation::OutputDiagnosticClass::Normal => {
                    ToolOutputDiagnosticClass::Normal
                }
                codex_utils_output_truncation::OutputDiagnosticClass::HighSignal => {
                    ToolOutputDiagnosticClass::HighSignal
                }
            },
            fragments,
            // Give the shared projection boundary the authoritative output so
            // it applies the model budget exactly once. The process status is
            // already preserved below as essential inline metadata, and the
            // existing artifact ID lets the boundary reuse the raw artifact.
            spillable_text: vec![displayed_output.replace("\r\n", "\n").into()],
            essential_inline: {
                let mut metadata = serde_json::json!({
                "chunk_id": &self.chunk_id,
                "exit_code": self.exit_code,
                "session_id": self.process_id,
                "session_capabilities": self.session_capabilities,
                "process_exited": self.process_exited,
                "output_drained": self.output_drained(),
                "execution_state": self.execution_state(),
                "wall_time_seconds": self.wall_time.as_secs_f64(),
                "original_token_count": self.original_token_count,
                "repair_notice": &self.repair_notice,
                "raw_output_artifact_id": raw_output_artifact_id,
                "output_reference": RawOutputArtifact::output_reference(self.raw_output_artifact.as_ref()),
                "raw_output_artifact_bytes": raw_output_artifact_bytes,
                "raw_output_artifact_error": raw_output_artifact_error,
                "raw_output_artifact_retention_limit_hit": raw_output_artifact_retention_limit_hit,
                "raw_output_artifact_retention_limit_reason": raw_output_artifact_retention_limit_reason,
                });
                if let Some(search) = self.mixed_search_summary() {
                    metadata["mixed_search"] = search;
                }
                if quiet_success {
                    metadata["quiet_success"] = true.into();
                    metadata["success"] = true.into();
                    metadata["retained_artifact_complete"] = true.into();
                    metadata["output_reduced"] = (!raw_output.is_empty()).into();
                    if let Some(selector) = self.missing_output_selector(
                        raw_output, displayed_output, None, raw_output_artifact_bytes,
                    ) {
                        metadata["recovery"] = serde_json::json!({
                            "tool":"read_tool_output", "arguments": {
                                "artifact_id":raw_output_artifact_id, "selectors":[selector]
                            }
                        });
                    }
                }
                if let Some(validation) = self.declared_validation_metadata() {
                    metadata["validation"] = validation;
                }
                if let Some(receipt) = &self.environment_receipt {
                    metadata["environment_receipt"] = serde_json::json!(receipt);
                }
                if let Some(call_id) = &self.validation_receipt_id {
                    metadata["validation_receipt_id"] = serde_json::json!(call_id);
                }
                if let Some(reference) = &self.criterion_evidence {
                    metadata["criterion_evidence"] = serde_json::json!(reference);
                }
                if let Some(error) = &self.error {
                    metadata["error"] = JsonValue::String(error.clone());
                }
                if let Some(failure) = self.tool_failure() {
                    metadata["tool_failure"] = serde_json::json!(failure);
                    metadata["success"] = false.into();
                }
                if self.original_token_count.is_some() {
                    metadata["original_token_count_is_approximate"] = JsonValue::Bool(true);
                }
                if let Some(notice) = self.output_decoding_notice() {
                    metadata["output_decoding_notice"] = JsonValue::String(notice.to_string());
                }
                metadata
            },
            requested_limit: self.requested_model_output_tokens(),
            predetermined_ranges: if deferred_summary {
                Vec::new()
            } else {
                predetermined_validation_ranges(raw_output, self.hook_command.as_deref())
            },
            predetermined_json_pointers: Vec::new(),
        }
    }

    fn requested_model_output_tokens(&self) -> Option<usize> {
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
        let outcome = match self.outcome_for_logging() {
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => OutputOutcome::Success,
            ToolOutputOutcome::Failure => OutputOutcome::Failure,
            ToolOutputOutcome::TimedOut => OutputOutcome::TimedOut,
            ToolOutputOutcome::Skipped => OutputOutcome::Skipped,
        };
        let hard_limit = self.truncation_policy.token_budget().min(10_000);
        resolve_projected_output_limits(
            self.requested_model_output_tokens(),
            outcome,
            classify_diagnostic(self.hook_command.as_deref(), raw_output),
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
            && !self.sandbox_denied
            && self.process_exited
            && self.exit_code == Some(0)
            && self
                .validation
                .as_ref()
                .is_some_and(crate::validation::CommandValidation::is_validation)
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
                    enabled: true,
                    applied_token_limit: Some(token_limit),
                    command_text: self.hook_command.as_deref(),
                },
                self.process_output.as_ref().and_then(|snapshot| {
                    // A terminal poll can contain only the last chunk. Never
                    // summarize previously delivered cumulative output again.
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
                }),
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
    pub(super) fn retained_terminal_output(&self, token_limit: usize) -> Option<&str> {
        if !self.process_exited
            || self.process_id.is_some()
            || !self.raw_output.is_empty()
            || self.quiet_success_applied()
            || self.output_ranges.is_none()
        {
            return None;
        }
        let snapshot = self.process_output.as_ref()?;
        if !snapshot.output_closed
            || !snapshot.aggregated_output_is_exact
            || snapshot.aggregated_output.is_empty()
            || snapshot.aggregated_output.len() > 4096
        {
            return None;
        }
        let output = std::str::from_utf8(&snapshot.aggregated_output).ok()?;
        (codex_utils_string::approx_token_count(output) <= token_limit).then_some(output)
    }

    pub(super) fn response_text_from_raw(&self, raw_output: &str) -> String {

        let projected = self.projected_model_output(raw_output, None);
        let mut fields = serde_json::Map::new();
        fields.insert("output_reference".into(), RawOutputArtifact::output_reference(self.raw_output_artifact.as_ref()));
        fields.insert("process_exited".into(), self.process_exited.into());
        fields.insert("execution_state".into(), self.execution_state().into());
        if let Some(drained) = self.output_drained() {
            fields.insert("output_drained".into(), drained.into());
        }
        if let Some(output) = self.retained_terminal_output(self.model_output_max_tokens()) {
            fields.insert("retained_output".into(), output.into());
            fields.insert("retained_output_complete".into(), true.into());
        }
        if let Some(receipt) = &self.environment_receipt {
            fields.insert("environment_receipt".into(), serde_json::json!(receipt));
        }
        if let Some(call_id) = &self.validation_receipt_id {
            fields.insert("validation_receipt_id".into(), serde_json::json!(call_id));
        }
        if let Some(reference) = &self.criterion_evidence {
            fields.insert("criterion_evidence".into(), serde_json::json!(reference));
        }
        if self.quiet_success_applied() {
            fields.insert("quiet_success".into(), true.into());
            fields.insert("success".into(), true.into());
            fields.insert("retained_artifact_complete".into(), true.into());
        }
        if let Some(failure) = self.tool_failure() {
            fields.insert("tool_failure".into(), serde_json::json!(failure));
            fields.insert("success".into(), false.into());
        }
        if let Some(code) = self.exit_code {
            fields.insert("exit_code".into(), code.into());
        }
        if let Some(id) = self.process_id {
            fields.insert("session_id".into(), id.into());
            // write_stdin's contract tells callers to inspect these before
            // sending input, interrupting, or polling a live session.
            if let Some(capabilities) = self.session_capabilities {
                fields.insert(
                    "session_capabilities".into(),
                    serde_json::json!(capabilities),
                );
            }
        }
        if (projected.reduced || self.output_decoding_notice().is_some())
            && let Some(id) = self
                .raw_output_artifact
                .as_ref()
                .and_then(|a| a.model_projection().0)
        {
            fields.insert("artifact_id".into(), id.to_string().into());
            let selectors = self.missing_output_selectors(
                raw_output,
                &projected.text,
                &projected.omitted_lines,
                self.raw_output_artifact
                    .as_ref()
                    .and_then(|artifact| artifact.model_projection().1),
            );
            if let Some(selector) = selectors.first() {
                fields.insert("recovery_selector".into(), selector.clone());
                if let Some(scope) = self.recovery_scope(&selectors) {
                    fields.insert("recovery_scope".into(), scope.into());
                }
                fields.insert(
                    "recovery".into(),
                    serde_json::json!({
                        "tool":"read_tool_output", "arguments": {
                            "artifact_id":id.to_string(), "selectors":selectors
                        }
                    }),
                );
            }
        }
        if let Some(search) = self.mixed_search_summary() {
            fields.insert("mixed_search".into(), search);
        }
        let mut text = projected.text;
        if self.process_exited && self.exit_code.is_none() {
            text.push_str("\nProcess exited without an available exit code");
        }
        if let Some(notice) = self.exit_code.and_then(windows_abnormal_exit_notice) {
            text.push_str(&format!("\n{notice}"));
        }
        if let Some(repair) = &self.repair_notice {
            text.push_str(&format!("\n{repair}"));
        }
        if let Some(notice) = self.output_decoding_notice() {
            text.push_str(&format!("\n{notice}"));
        }
        fields.insert("output".into(), text.into());
        if let Some(validation) = self.declared_validation_metadata() {
            fields.insert("validation".into(), validation);
        }
        JsonValue::Object(fields).to_string()
    }
}

fn predetermined_validation_ranges(
    raw_output: &str,
    command_text: Option<&str>,
) -> Vec<ToolOutputProjectionRange> {
    if classify_diagnostic(command_text, raw_output)
        != codex_utils_output_truncation::OutputDiagnosticClass::HighSignal
    {
        return Vec::new();
    }
    let total_lines = raw_output.lines().count();
    if total_lines <= 200 {
        return Vec::new();
    }
    crate::validation_task::validation_diagnostic_range(
        "validation:diagnostics",
        raw_output.as_bytes(),
    )
    .into_iter()
    .collect()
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
