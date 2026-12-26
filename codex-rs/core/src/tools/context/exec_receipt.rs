//! Owns the receipt fields sent with command output.

use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolOutputProjectionRange;
use codex_utils_output_truncation::classify_diagnostic;
use serde_json::Value as JsonValue;

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::QUIET_SUCCESS_SUMMARY;
use crate::tools::context::ToolOutput;
use crate::tools::context::windows_abnormal_exit_notice;

const NO_EXIT_CODE: &str = "\nProcess exited without an available exit code";

impl ExecCommandToolOutput {
    pub(in crate::tools::context) fn projection_metadata_from_raw(&self, raw_output: &str) -> ToolOutputProjectionMetadata {
        let (raw_output_artifact_id, raw_output_artifact_bytes, raw_output_artifact_error) = self
            .raw_output_artifact
            .as_ref()
            .map_or((None, None, None), |artifact| {
                let (id, bytes, error) = artifact.model_projection();
                (id.map(|id| id.to_string()), bytes, error)
            });
        let raw_output_artifact_retention_limit_reason = self
            .raw_output_artifact
            .as_ref()
            .and_then(RawOutputArtifact::retention_limit);
        let raw_output_artifact_retention_limit_hit = raw_output_artifact_retention_limit_reason.is_some();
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
                streams: self.exact_projection_streams()
                    .map(|(stdout, stderr)| (stdout.to_owned(), stderr.to_owned())),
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
            diagnostic_class: classify_diagnostic(self.hook_command.as_deref(), raw_output),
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
                if let Some(provenance) = self.completion_provenance() {
                    metadata["completion_provenance"] = provenance;
                }
                if let Some(search) = self.mixed_search_summary() {
                    metadata["mixed_search"] = search;
                }
                if let Some(success) = Self::reported_success(self.command_outcome(self.result_outcome())) {
                    metadata["success"] = success.into();
                }
                if quiet_success {
                    metadata["quiet_success"] = true.into();
                    metadata["retained_artifact_complete"] = true.into();
                    metadata["output_reduced"] = (!raw_output.is_empty()).into();
                    if let Some(selector) = self.missing_output_selector(
                        raw_output, displayed_output, None, raw_output_artifact_bytes,
                    ) {
                        metadata["recovery"] = crate::tools::command_output_artifact::recovery_recipe(raw_output_artifact_id, [selector]);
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

    pub(in crate::tools::context) fn response_text_from_raw(&self, raw_output: &str) -> String {

        let projected = self.projected_model_output(raw_output, None);
        let mut fields = serde_json::Map::new();
        fields.insert("output_reference".into(), RawOutputArtifact::output_reference(self.raw_output_artifact.as_ref()));
        fields.insert("process_exited".into(), self.process_exited.into());
        fields.insert("execution_state".into(), serde_json::json!(self.execution_state()));
        if let Some(provenance) = self.completion_provenance() {
            fields.insert("completion_provenance".into(), provenance);
        }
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
        if let Some(success) = Self::reported_success(self.command_outcome(self.result_outcome())) {
            fields.insert("success".into(), success.into());
        }
        if self.quiet_success_applied() {
            fields.insert("quiet_success".into(), true.into());
            fields.insert("retained_artifact_complete".into(), true.into());
        }
        if let Some(code) = self.exit_code {
            fields.insert("exit_code".into(), code.into());
        }
        if let Some(handle) = self.collection_handle() {
            fields.insert("continuation".into(), serde_json::json!(handle));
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
                    fields.insert("recovery_scope".into(), serde_json::json!(scope));
                }
                fields.insert(
                    "recovery".into(),
                    crate::tools::command_output_artifact::recovery_recipe(id.to_string(), selectors),
                );
            }
        }
        if let Some(search) = self.mixed_search_summary() {
            fields.insert("mixed_search".into(), search);
        }
        let mut text = projected.text;
        if self.process_exited && self.exit_code.is_none() {
            text.push_str(NO_EXIT_CODE);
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
