//! Owns the turn-control signal derived from a command result.

use codex_tools::ToolOutput;
use codex_tools::ToolOutputOutcome;
use serde_json::Value as JsonValue;

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::check_result::attach_checks;
use crate::tools::context::semantic_evidence::command_evidence;
use crate::tools::context::semantic_evidence::command_failure_signature;
use crate::tools::context::semantic_evidence::semantic_sampling_signal;

impl ExecCommandToolOutput {
    pub(super) fn command_signal(&self) -> Option<JsonValue> {
        let outcome = self.outcome_for_logging();
        let mut signal = match outcome {
            ToolOutputOutcome::Success | ToolOutputOutcome::Failure => {
                let failed = outcome == ToolOutputOutcome::Failure;
                let evidence = command_evidence(&self.raw_output, self.checks.as_ref(), failed);
                let failure_signature = failed.then(|| command_failure_signature(&evidence, self.exit_code));
                Some(semantic_sampling_signal(evidence, failure_signature))
            }
            ToolOutputOutcome::Yielded => Some(serde_json::json!({})),
            ToolOutputOutcome::TimedOut | ToolOutputOutcome::Skipped => None,
        }?;
        signal["process_observation_progress"] =
            serde_json::json!(!self.raw_output.is_empty() || self.process_exited);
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
        if let Some(duration) = self
            .process_output
            .as_ref()
            .and_then(|output| output.process_duration)
        {
            signal["process_duration_ms"] =
                serde_json::json!(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        }
        if let Some(process_id) = self.process_id {
            signal["background_process_id"] = serde_json::json!(process_id);
        }
        // The last poll of a check can carry only the end of its output.
        let whole_output = self
            .process_output
            .as_ref()
            .map_or(self.raw_output.as_slice(), |output| output.aggregated_output.as_slice());
        attach_checks(
            &mut signal,
            whole_output,
            self.checks.as_ref(),
            self.exit_code,
            self.command_outcome(None),
        );
        Some(signal)
    }
}
