//! Owns the observed facts of one unified exec result.

use std::sync::Arc;
use std::time::Duration;

use codex_code_mode::command_outcome::CommandExit;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_code_mode::command_outcome::CommandResult;
use codex_code_mode::command_outcome::ENVIRONMENT_CRASH_PREFIX;
use codex_code_mode::command_outcome::ExecObservationReason;
use codex_code_mode::command_outcome::ExecShutdownStatus;
use codex_code_mode::command_outcome::ExecutionState;
use codex_command_analysis::checks::CommandChecks;
use codex_utils_output_truncation::OutputDiagnosticClass;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::classify_diagnostic;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::tools::command_output_artifact::RawOutputArtifact;
use super::mixed_search::BoundSearch;
use super::mixed_search::CommandExitEvidence;

const OUTPUT_NOT_UTF8: &str =
    "Output contained invalid UTF-8 bytes, which were replaced with U+FFFD. The displayed text is not byte-exact.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExecSessionCapabilities {
    /// Creation identity; numeric IDs alone are never authority across runtimes.
    pub incarnation: uuid::Uuid,
    // Project this owner observation at the top level, not as a control capability.
    #[serde(skip)]
    pub(crate) output_drained: bool,
    pub stdin: bool,
    pub close_stdin: bool,
    pub interrupt: bool,
    pub cancellation: bool,
    pub polling: bool,
    /// Cancellation disposition from the retained process owner, not root exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown: Option<ExecShutdownStatus>,
    /// Latest owner-observed silence interval, independent of display reduction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<ExecSilenceObservation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExecSilenceObservation {
    pub silent_for_ms: u64,
    /// How long the whole process tree has used practically no processor time or disk. Zero
    /// while it works. Absent where that was not measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_for_ms: Option<u64>,
    pub reason: ExecObservationReason,
    pub process_exited: bool,
    pub termination_requested: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecCommandToolOutput {
    pub(crate) search_scope: Option<Arc<BoundSearch>>,
    pub(crate) environment_receipt: Option<codex_utils_pty::process_observation::ProcessStartSnapshot>,
    /// Bounded process-owned streams, separate from the display projection.
    pub(crate) process_output: Option<Arc<crate::unified_exec::ProcessOutputSnapshot>>,
    pub(crate) error: Option<String>,
    /// The checks that the launch makes. They say nothing about its success.
    pub checks: Option<CommandChecks>,
    pub event_call_id: String,
    pub chunk_id: String,
    pub wall_time: Duration,
    /// Raw bytes returned for this unified exec call before any truncation.
    pub raw_output: Vec<u8>,
    /// Exact coordinates supplied by the collector, never inferred from artifact size.
    pub(crate) output_ranges: Option<crate::unified_exec::head_tail_buffer::OutputChunkRanges>,
    /// This poll's buffer retained all bytes. Independent of whether display
    /// notices or interleaved decoding prevent mapping into the cumulative log.
    pub(crate) collector_complete: Option<bool>,
    /// Producer byte ranges consumed by this receipt, independently per pipe.
    pub(crate) stream_ranges: Option<[std::ops::Range<u64>; 2]>,
    pub(crate) stream_chunks: Option<[String; 2]>,
    pub truncation_policy: TruncationPolicy,
    pub max_output_tokens: Option<usize>,
    pub process_id: Option<u32>,
    pub session_capabilities: Option<ExecSessionCapabilities>,
    pub exit_code: Option<i32>,
    /// Whether the process has exited, even if its output pipe is still draining
    /// or the platform did not provide an exit code.
    pub process_exited: bool,
    /// Exit 1 from a classified search, alone or at the end of a script, means no matches.
    pub search_no_match: bool,
    pub original_token_count: Option<usize>,
    pub hook_command: Option<String>,
    /// Local execution cwd retained for `PostToolUse`, independent of the
    /// collecting turn. An unset cwd keeps the collecting turn's working directory.
    pub tool_cwd: Option<codex_utils_path_uri::PathUri>,
    pub raw_output_artifact: Option<RawOutputArtifact>,
    pub repair_notice: Option<String>,
    pub(crate) end_publication: Option<crate::tools::command_execution::EndPublication>,
    /// Deferred results already in history that no request has carried yet.
    ///
    /// Carried on every poll while they are pending so an agent waiting on an
    /// unrelated process learns that the answer it deferred has arrived,
    /// instead of polling until its cell's hard deadline.
    pub pending_deferred_completions: Vec<String>,
}

impl ExecCommandToolOutput {
    pub(crate) fn is_check(&self) -> bool {
        self.checks.as_ref().is_some_and(CommandChecks::has_checks)
    }

    /// All output of a check is a diagnosis.
    pub(super) fn diagnostic_class(&self, raw_output: &str) -> OutputDiagnosticClass {
        if self.is_check() {
            OutputDiagnosticClass::HighSignal
        } else {
            classify_diagnostic(raw_output)
        }
    }

    pub(super) fn completion_provenance(&self) -> Option<JsonValue> {
        self.end_publication.map(|status| serde_json::json!({
            "source": "direct_command_end",
            "end_publication": status,
        }))
    }

    fn exit_evidence(&self) -> CommandExitEvidence<'_> {
        let eligible = self.process_exited && self.process_id.is_none()
            && self.error.is_none()
            && self.session_capabilities.is_none_or(|caps| caps.shutdown.is_none());
        CommandExitEvidence {
            code: self.exit_code,
            // Exit 1 of a check is a failure, also when its script ends in a search.
            classified_search: self.search_no_match && !self.is_check(),
            snapshot: self.process_output.as_deref().filter(|_| eligible),
        }
    }

    pub(super) fn result_outcome(&self) -> Option<CommandResult> {
        self.exit_evidence().result(self.search_scope.as_deref())
    }

    pub(super) fn command_outcome(&self, result: Option<CommandResult>) -> CommandOutcome {
        CommandOutcome {
            exit: self.exit_evidence().classify(result),
            result,
            exited: self.process_exited,
            has_handle: self.process_id.is_some(),
            drained: self.output_drained(),
            failure: self.error.is_some(),
            shutdown: self.session_capabilities.and_then(|caps| caps.shutdown),
            pending: !self.pending_deferred_completions.is_empty(),
        }
    }

    /// The `success` field of a script or direct result. Absent while a live
    /// handle or undrained output leaves the verdict open; an unknown exit or
    /// a shutdown closes it as `Some(None)`.
    pub(super) fn reported_success(facts: CommandOutcome) -> Option<Option<bool>> {
        (facts.closed() && facts.drained == Some(true)).then(|| facts.success())
    }

    pub(crate) fn terminal_success(&self) -> Option<bool> {
        self.command_outcome(self.result_outcome()).success()
    }

    pub(crate) fn search_no_match_is_success(&self) -> bool {
        self.command_outcome(self.result_outcome()).exit == CommandExit::SearchMiss
    }

    pub(super) fn execution_state(&self) -> ExecutionState {
        ExecutionState::observed(self.process_exited, self.process_id.is_some())
    }

    pub(super) fn output_decoding_notice(&self) -> Option<&'static str> {
        std::str::from_utf8(&self.raw_output).err().map(|_| {
            OUTPUT_NOT_UTF8
        })
    }
}

/// Windows reports an abnormal termination as an NTSTATUS exit code, which reads
/// like an ordinary failure status unless it is named.
pub(crate) fn windows_abnormal_exit_notice(exit_code: i32) -> Option<String> {
    let status = u32::from_ne_bytes(exit_code.to_ne_bytes());
    let (name, meaning) = match status {
        0xC000_0005 => ("STATUS_ACCESS_VIOLATION", "invalid memory access"),
        0xC000_001D => ("STATUS_ILLEGAL_INSTRUCTION", "illegal CPU instruction"),
        0xC000_0094 => ("STATUS_INTEGER_DIVIDE_BY_ZERO", "integer division by zero"),
        0xC000_00FD => ("STATUS_STACK_OVERFLOW", "stack overflow"),
        0xC000_0135 => ("STATUS_DLL_NOT_FOUND", "a required DLL was not found"),
        0xC000_0142 => ("STATUS_DLL_INIT_FAILED", "DLL initialization failed"),
        0xC000_0374 => ("STATUS_HEAP_CORRUPTION", "heap corruption"),
        0xC000_0409 => (
            "STATUS_STACK_BUFFER_OVERRUN",
            "fail-fast abort or stack buffer overrun",
        ),
        0x8000_0003 => ("STATUS_BREAKPOINT", "breakpoint or debug assertion"),
        _ => return None,
    };
    Some(format!(
        "{ENVIRONMENT_CRASH_PREFIX}exit code {exit_code} is Windows status 0x{status:08X} {name} ({meaning}): the process crashed rather than reporting a failure."
    ))
}
