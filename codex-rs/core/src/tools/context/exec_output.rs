use crate::tools::command_output_artifact::RawOutputArtifact;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::telemetry_preview;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde::Serialize;
use serde_json::Value as JsonValue;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;

use super::attach_command_validation;
use super::command_evidence;
use super::command_failure_signature;
use super::declared_lineage_evidence;
use super::ExecCommandToolOutput;
use super::ExecOutputEncoding;
use super::ExecSessionCapabilities;
use codex_code_mode::command_outcome::{CommandExit, CommandResult, ExecutionState};
use super::executor_sandbox_denial_failure;
use super::function_tool_response;
use super::windows_abnormal_exit_notice;

impl ExecCommandToolOutput {
    pub(crate) fn collection_handle(&self) -> Option<codex_protocol::tool_failure::ToolOperationHandle> {
        self.process_id.zip(self.session_capabilities)
            .filter(|(_, capabilities)| capabilities.polling)
            .map(|(id, capabilities)| {
                codex_protocol::tool_failure::ToolOperationHandle::process_collection(
                    id, capabilities.incarnation,
                )
            })
    }

    /// Only a definitive collection settles a validation launch. Successful
    /// termination acknowledges cancellation, not a passing check.
    pub(crate) fn collected_command_passed(&self) -> Option<bool> {
        // A check requires zero; no search or diff analysis is needed.
        self.command_outcome(None).validation_passed()
    }

    fn response_from_raw(&self, call_id: &str, payload: &ToolPayload, raw_output: &str) -> ResponseInputItem {
        function_tool_response(
            call_id,
            payload,
            vec![FunctionCallOutputContentItem::InputText {
                text: self.response_text_from_raw(raw_output),
            }],
            Some(self.success_for_logging()),
        )
    }
}

/// A validated negative-search receipt, not a newly executed process or retained streams.
impl ToolOutput for ExecCommandToolOutput {
    fn tool_failure(&self) -> Option<ToolFailure> {
        self.sandbox_denied.then(executor_sandbox_denial_failure)
    }

    fn code_mode_failure_is_error(&self) -> bool {
        false
    }

    fn log_preview(&self) -> String {
        telemetry_preview(String::from_utf8_lossy(&self.raw_output).as_ref())
    }

    fn success_for_logging(&self) -> bool {
        self.outcome_for_logging() == ToolOutputOutcome::Success
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        let facts = self.command_outcome(self.result_outcome());
        if facts.failure {
            ToolOutputOutcome::Failure
        } else if facts.has_handle {
            ToolOutputOutcome::Yielded
        } else {
            ToolOutputOutcome::from_success(facts.control_succeeded())
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        let outcome = self.outcome_for_logging();
        // Successful observations may be source text, diffs, or external data.
        // Diagnostic normalization must not erase their whitespace, values, or metadata.
        let mut signal = match outcome {
            ToolOutputOutcome::Success | ToolOutputOutcome::Failure => {
                let evidence = command_evidence(&self.raw_output, self.hook_command.as_deref(), outcome);
                let failure_signature = (outcome == ToolOutputOutcome::Failure)
                    .then(|| command_failure_signature(&evidence, self.exit_code));
                Some(super::semantic_evidence::semantic_sampling_signal(evidence, failure_signature))
            }
            ToolOutputOutcome::Yielded => Some(serde_json::json!({})),
            ToolOutputOutcome::TimedOut | ToolOutputOutcome::Skipped => None,
        }?;
        signal["process_observation_progress"] =
            serde_json::json!(!self.raw_output.is_empty() || self.process_exited);
        signal["empty_output"] = serde_json::json!(self.raw_output.is_empty());
        signal["command_evidence"] = serde_json::json!(true);
        if let Some(passed) = self.collected_command_passed() {
            signal["collected_command_passed"] = serde_json::json!(passed);
        }
        // Capture completeness is independent of the exit result and of
        // display reduction. Missing or pending artifacts do not imply loss.
        if self.process_exited && self.process_id.is_none()
            && matches!(self.raw_output_artifact.as_ref(),
                Some(RawOutputArtifact::Failed { .. } | RawOutputArtifact::Stored {
                    finalized: true, truncated: true, ..
                }))
        {
            signal["command_log_capture_incomplete"] = serde_json::json!(true);
        }
        if let Some(artifact) = &self.raw_output_artifact
            && let (Some(id), _, _) = artifact.model_projection()
        {
            // Retained diagnostics are recovery data, not validation proof.
            signal["native_output_artifact_id"] = serde_json::json!(id.to_string());
        }
        if let Some(duration) = self
            .process_output
            .as_ref()
            .and_then(|output| output.process_duration)
        {
            signal["process_duration_ms"] =
                serde_json::json!(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        }
        if outcome == ToolOutputOutcome::Success
            && let Some(evidence) = declared_lineage_evidence(&self.raw_output)
        {
            signal["declared_lineage"] = evidence;
        }
        if let Some(process_id) = self.process_id {
            signal["background_process_id"] = serde_json::json!(process_id);
        }
        let validation_output = self
            .process_output
            .as_ref()
            .map_or(self.raw_output.as_slice(), |output| {
                output.aggregated_output.as_slice()
            });
        attach_command_validation(
            &mut signal,
            validation_output,
            self.validation.as_ref(),
            self.exit_code,
            self.process_exited && self.error.is_none() && !self.sandbox_denied,
        );
        Some(signal)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let mut canonical = CanonicalToolResult::bytes(self.raw_output.clone());
        // This identity describes the current poll, not a cumulative capture.
        // Exact storage of display notices cannot repair missing producer bytes.
        canonical.complete = self.output_ranges.as_ref().is_some_and(|ranges| {
            ranges.gap.is_none()
                && ranges.range.end.checked_sub(ranges.range.start)
                    == Some(self.raw_output.len() as u64)
        });
        Some(canonical)
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        Some(self.projection_metadata_from_raw(raw_output.as_ref()))
    }

    fn to_response_item_with_projection_metadata(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> (ResponseInputItem, Option<ToolOutputProjectionMetadata>) {
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        (
            self.response_from_raw(call_id, payload, raw_output.as_ref()),
            Some(self.projection_metadata_from_raw(raw_output.as_ref())),
        )
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        self.response_from_raw(call_id, payload, raw_output.as_ref())
    }

    fn post_tool_use_id(&self, call_id: &str) -> String {
        if self.event_call_id.is_empty() {
            call_id.to_string()
        } else {
            self.event_call_id.clone()
        }
    }

    fn post_tool_use_input(&self, _payload: &ToolPayload) -> Option<JsonValue> {
        self.hook_command
            .as_ref()
            .map(|command| serde_json::json!({ "command": command }))
    }

    fn post_tool_use_cwd(&self) -> Option<codex_utils_path_uri::PathUri> {
        self.tool_cwd.clone()
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        if self.process_id.is_some() || self.hook_command.is_none() {
            return None;
        }

        Some(JsonValue::String(
            self.truncated_output(self.model_output_max_tokens()),
        ))
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        let budget = self
            .max_output_tokens
            .unwrap_or(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS)
            .min(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS);
        self.code_mode_result_with_budget(payload, budget)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> JsonValue {
        #[derive(Serialize)]
        struct StreamDigests {
            stdout_sha256: String,
            stderr_sha256: String,
            stdout_bytes: u64,
            stderr_bytes: u64,
        }

        #[derive(Serialize)]
        struct UnifiedExecCodeModeResult {
            #[serde(skip_serializing_if = "Option::is_none")]
            validation_receipt_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            process_resources: Option<codex_utils_pty::ProcessResources>,
            #[serde(skip_serializing_if = "Option::is_none")]
            stream_digests: Option<StreamDigests>,
            #[serde(skip_serializing_if = "Option::is_none")]
            criterion_evidence: Option<codex_agent_task_store::CriterionEvidenceRef>,
            #[serde(skip_serializing_if = "Option::is_none")]
            environment_receipt: Option<codex_utils_pty::process_observation::ProcessStartSnapshot>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_failure: Option<ToolFailure>,
            #[serde(skip_serializing_if = "Option::is_none")]
            quiet_success: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            success: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            stdout: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            stderr: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            terminal_stderr_preview: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            retained_output: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            retained_output_complete: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            stream_ranges: Option<[std::ops::Range<u64>; 2]>,
            stream_chunks_complete: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            streams_complete: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_encoding: Option<ExecOutputEncoding>,
            #[serde(skip_serializing_if = "Option::is_none")]
            stream_decode_error: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            chunk_id: Option<String>,
            wall_time_seconds: f64,
            exit_code: Option<i32>,
            execution_state: ExecutionState,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_id: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_capabilities: Option<ExecSessionCapabilities>,
            #[serde(skip_serializing_if = "Option::is_none")]
            continuation: Option<codex_protocol::tool_failure::ToolOperationHandle>,
            process_exited: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_drained: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            search_no_match: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            outcome: Option<CommandResult>,
            #[serde(skip_serializing_if = "Option::is_none")]
            mixed_search: Option<JsonValue>,
            output_complete: bool,
            output_reduced: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            delivered_view_bytes: Option<usize>,
            rendered_view_bytes: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            represented_producer_bytes: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            produced_stdout_bytes: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            original_token_count: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            original_token_count_is_approximate: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            raw_output_artifact_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            raw_output_artifact_bytes: Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            raw_output_artifact_error: Option<String>,
            raw_output_artifact_retention_limit_hit: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            raw_output_artifact_retention_limit_reason: Option<codex_tool_artifacts::RetentionLimitReason>,
            #[serde(skip_serializing_if = "Option::is_none")]
            repair: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_decoding_notice: Option<&'static str>,
            output: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            recovery_selector: Option<JsonValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            recovery: Option<JsonValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            recovery_scope: Option<super::exec_recovery::RecoveryScope>,
            #[serde(skip_serializing_if = "Option::is_none")]
            validation: Option<JsonValue>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            pending_deferred_completions: Vec<String>,
            // A printed result names these scopes in place of `output_reduced`
            // and `streams_complete`. They are real fields, last and in display
            // order, so a script can branch on the names the model was shown.
            current_chunk_display_complete: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            cumulative_streams_complete: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            retained_artifact_complete: Option<bool>,
            output_reference: JsonValue,
        }

        let (raw_output_artifact_id, raw_output_artifact_bytes, raw_output_artifact_error) =
            match self.raw_output_artifact.as_ref() {
                Some(artifact) => {
                    let (id, bytes, error) = artifact.model_projection();
                    (id.map(|id| id.to_string()), bytes, error)
                }
                None => (None, None, None),
            };
        // Output is this poll's chunk, including an empty terminal drain.
        // Terminal exact streams expose only this receipt's producer ranges;
        // previously consumed prefixes remain in the retained transcript.
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        // A script shows this result to the model only by printing it into
        // its cell. Bound it to fit there, so the command's own projection,
        // with its summary and artifact recovery, is the only reduction; the
        // direct response keeps the requested budget.
        // The original arguments distinguish an explicit small cap from a
        // learned/default command limit. Neither defaults nor the direct-call
        // ceiling should defeat a deliberately raised cell budget.
        let args = match payload {
            ToolPayload::Function { arguments } => serde_json::from_str::<JsonValue>(arguments).ok(),
            _ => None,
        };
        let requested = args
            .as_ref()
            .and_then(|args| args["max_output_tokens"].as_u64())
            .and_then(|limit| usize::try_from(limit).ok());
        let encoding = args.as_ref().and_then(|args| {
            serde_json::from_value::<ExecOutputEncoding>(args.get("output_encoding")?.clone()).ok()
        });
        let limits = resolve_projected_output_limits(
            Some(requested.unwrap_or(budget)),
            OutputOutcome::Success,
            codex_utils_output_truncation::OutputDiagnosticClass::Normal,
            budget,
        );
        let model_output = self.projected_model_output_at_limit(raw_output.as_ref(), limits);
        let output_reduced = model_output.reduced;
        let output = model_output.text;
        let recovery_selectors = self.missing_output_selectors(
            &raw_output,
            &output,
            &model_output.omitted_lines,
            raw_output_artifact_bytes,
        );
        let recovery_selector = recovery_selectors.first().cloned();

        // Exact programmatic access does not inherit the display-token budget.
        // Never offer a truncated or lossy string as JSON. Larger/binary streams
        // remain unavailable here; the combined output artifact is still retained.
        let locator_only = self.exit_code == Some(0) && self.process_id.is_none()
            && self.session_capabilities.is_none_or(|caps| caps.shutdown.is_none())
            && self.error.is_none() && !self.sandbox_denied
            && self.process_exited && self.raw_output_artifact.as_ref().is_some_and(RawOutputArtifact::capture_finalized_complete)
            && !self.raw_output_artifact.as_ref().is_some_and(RawOutputArtifact::retention_limit_hit)
            && raw_output_artifact_id.is_some() && raw_output_artifact_error.is_none()
            && matches!(payload, ToolPayload::Function { arguments } if serde_json::from_str::<JsonValue>(arguments)
                .is_ok_and(|args| args["artifact_only_on_success"].as_bool() == Some(true)
                    && args["tty"].as_bool() != Some(true) && args["pipe_stdin"].as_bool() != Some(true)));
        // Only decode finalized per-pipe bytes consumed by this receipt.
        // Never reinterpret the merged transcript or replay prior poll bytes.
        let decoded = encoding.filter(|_| !locator_only).and_then(|encoding| {
            let snapshot = self.process_output.as_ref()?;
            let ranges = self.stream_ranges.as_ref()?;
            if !(self.process_exited
                && self.process_id.is_none()
                && self.error.is_none()
                && snapshot.output_closed
                && snapshot.streams_are_exact
                && ranges[0] == (0..snapshot.stdout.len() as u64)
                && ranges[1] == (0..snapshot.stderr.len() as u64)
                && snapshot.stdout.len() + snapshot.stderr.len()
                    <= crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES)
            {
                return None;
            }
            Some([
                encoding.decode(&snapshot.stdout)?,
                encoding.decode(&snapshot.stderr)?,
            ])
        });
        let streams = if encoding.is_some() {
            decoded.as_ref()
        } else {
            self.stream_chunks.as_ref().filter(|_| !locator_only)
        };
        let stream_chunks_complete = streams.is_some();
        let streams_complete = Some(stream_chunks_complete && self.process_exited && self.process_id.is_none() && self.stream_ranges.as_ref()
            .is_some_and(|ranges| ranges.iter().all(|range| range.start == 0)));
        let (stdout, stderr) = streams
            .map(|[stdout, stderr]| (Some(stdout.clone()), Some(stderr.clone())))
            .unwrap_or_default();
        let raw_output_artifact_retention_limit_reason = self
            .raw_output_artifact
            .as_ref()
            .and_then(RawOutputArtifact::retention_limit);
        let retained_output = (!locator_only).then(|| self.retained_terminal_output(limits.applied_limit)).flatten().map(str::to_owned);
        let exact_view_count = |count: Option<usize>| {
            if count == Some(0) {
                return Some(0);
            }
            // Lossy decoding and buffer-inserted gap notices break the mapping
            // to the producer. An exact chunk or transcript binds it.
            count.filter(|_| {
                matches!(raw_output, std::borrow::Cow::Borrowed(_))
                    && (self.output_ranges.as_ref().is_some_and(|r| {
                        r.gap.is_none()
                            && r.range.end.checked_sub(r.range.start) == Some(self.raw_output.len() as u64)
                    }) || self.process_output.as_ref().is_some_and(|s| {
                        s.aggregated_output_is_exact && s.aggregated_output == self.raw_output
                    }))
            })
        };
        let outcome = self.result_outcome();
        let facts = self.command_outcome(outcome);
        // A final drain may carry no bytes or just the compiler's footer.
        // Give the failure item the diagnostic without replaying earlier stream
        // deltas or treating a combined log as stderr.
        let terminal_stderr_preview = self.process_output.as_ref()
            .filter(|snapshot| {
                streams_complete != Some(true)
                    && encoding.is_none()
                    && self.exit_code.is_some_and(|exit| exit != 0)
                    && facts.closed()
                    && facts.success() == Some(false)
                    && !facts.failure
                    && facts.shutdown.is_none()
                    && snapshot.output_closed
                    && snapshot.streams_are_exact
                    && !snapshot.stderr.is_empty()
            })
            .and_then(|snapshot| std::str::from_utf8(&snapshot.stderr).ok())
            .filter(|text| !text.trim().is_empty() && Some(*text) != stderr.as_deref())
            .map(crate::tools::code_mode::failure_ui::bounded_stderr);
        let terminal = self.process_output.as_deref()
            .filter(|_| facts.closed() && facts.drained == Some(true));
        let result = UnifiedExecCodeModeResult {
            validation_receipt_id: self.validation_receipt_id.clone(),
            process_resources: terminal.and_then(|snapshot| snapshot.process_resources),
            stream_digests: terminal
                .filter(|_| !facts.failure && facts.shutdown.is_none())
                .and_then(|snapshot| snapshot.stream_digests)
                .map(|[stdout, stderr]| StreamDigests {
                    stdout_sha256: hex::encode(stdout.sha256),
                    stderr_sha256: hex::encode(stderr.sha256),
                    stdout_bytes: stdout.bytes,
                    stderr_bytes: stderr.bytes,
                }),
            criterion_evidence: self.criterion_evidence.clone(),
            output_reference: RawOutputArtifact::output_reference(self.raw_output_artifact.as_ref()),
            environment_receipt: self.environment_receipt.clone(),
            tool_failure: self.tool_failure(),
            quiet_success: self.quiet_success_applied().then_some(true),
            // Report the owner's outcome for ordinary and quiet commands alike.
            // A live handle, unknown exit or shutdown is not a completed check.
            success: if self.sandbox_denied {
                Some(false)
            } else if facts.closed() && facts.drained == Some(true) {
                facts.success()
            } else {
                None
            },
            current_chunk_display_complete: !output_reduced,
            rendered_view_bytes: output.len(),
            delivered_view_bytes: exact_view_count(model_output.displayed_source_bytes),
            represented_producer_bytes: exact_view_count(model_output.represented_producer_bytes),
            produced_stdout_bytes: self.process_output.as_ref()
                .filter(|s| self.process_exited && s.output_closed && s.streams_are_exact)
                .map(|s| s.stdout.len()),
            cumulative_streams_complete: streams_complete,
            retained_artifact_complete: raw_output_artifact_id.as_ref().map(|_| {
                self.process_exited
                    && self
                        .raw_output_artifact
                        .as_ref()
                        .is_some_and(RawOutputArtifact::capture_finalized_complete)
                    && self.process_id.is_none()
                    && raw_output_artifact_error.is_none()
                    && raw_output_artifact_retention_limit_reason.is_none()
            }),
            recovery_scope: self.recovery_scope(&recovery_selectors),
            recovery: raw_output_artifact_id
                .as_ref()
                .filter(|_| !recovery_selectors.is_empty())
                .map(|artifact_id| {
                    serde_json::json!({
                        "tool":"read_tool_output", "arguments": {
                            "artifact_id":artifact_id, "selectors":recovery_selectors
                        }
                    })
                }),
            error: self
                .error
                .clone()
                .or_else(|| self.exit_code.and_then(windows_abnormal_exit_notice)),
            stdout,
            stderr,
            terminal_stderr_preview,
            retained_output_complete: retained_output.as_ref().map(|_| true),
            retained_output,
            stream_ranges: self.stream_ranges.clone(),
            stream_chunks_complete,
            streams_complete,
            output_encoding: encoding,
            stream_decode_error: (encoding.is_some() && decoded.is_none() && !locator_only)
                .then_some("complete separate streams are unavailable or invalid in the selected encoding"),
            recovery_selector,
            chunk_id: (!self.chunk_id.is_empty()).then(|| self.chunk_id.clone()),
            wall_time_seconds: self.wall_time.as_secs_f64(),
            exit_code: self.exit_code,
            execution_state: self.execution_state(),
            session_id: self.process_id,
            session_capabilities: self.session_capabilities,
            // The same callable handle must survive storage in a cell and
            // projection into the model's live-command receipt. An exited
            // process may still have a session while its output drains.
            continuation: self.collection_handle(),
            process_exited: self.process_exited,
            output_drained: facts.drained,
            search_no_match: (facts.exit == CommandExit::SearchMiss).then_some(true),
            outcome,
            mixed_search: streams.filter(|_| streams_complete == Some(true))
                .and_then(|[stdout, stderr]| self.mixed_search(stdout, stderr)),
            output_complete: self.process_exited
                && self.process_id.is_none()
                && self
                    .process_output
                    .as_ref()
                    .is_some_and(|snapshot| {
                        snapshot.output_closed
                            && snapshot.aggregated_output_is_exact
                            && snapshot.aggregated_output == self.raw_output
                    })
                && std::str::from_utf8(&self.raw_output).is_ok()
                && !output_reduced
                && raw_output_artifact_bytes
                    .is_none_or(|bytes| bytes <= self.raw_output.len() as u64),
            output_reduced,
            original_token_count: self.original_token_count,
            original_token_count_is_approximate: self.original_token_count.map(|_| true),
            raw_output_artifact_id,
            raw_output_artifact_bytes,
            raw_output_artifact_error,
            raw_output_artifact_retention_limit_hit: raw_output_artifact_retention_limit_reason.is_some(),
            raw_output_artifact_retention_limit_reason,
            repair: self.repair_notice.clone(),
            output_decoding_notice: self.output_decoding_notice(),
            validation: self.declared_validation_metadata(),
            output,
            pending_deferred_completions: self.pending_deferred_completions.clone(),
        };

        serde_json::to_value(result).unwrap_or_else(|err| {
            JsonValue::String(format!("failed to serialize exec result: {err}"))
        })
    }
}
