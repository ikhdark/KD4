mod dispatch;
mod exec_output;
mod exec_projection;
mod exec_recovery;
mod function_output;
mod mcp_output;
mod patch_output;

pub use codex_tools::ToolOutput;
pub use codex_tools::ToolPayload;

use crate::context_manager::truncate_function_output_payload;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_code_mode::CancellationCause;
use codex_code_mode::command_outcome::{CommandExit, CommandOutcome, CommandResult, ExecutionState};
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::CanonicalToolResult;
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::ToolName;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::code_mode_tool_search_result;
use codex_tools::telemetry_preview;
use codex_utils_output_truncation::TruncationPolicy;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub(crate) use dispatch::ToolDispatchAbort;
pub(crate) use dispatch::ToolDispatchSettlement;
pub(crate) use dispatch::ToolDispatchState;
pub(crate) use dispatch::ToolEffectRecovery;
pub(crate) use function_output::FunctionToolFailureOutput;
pub use function_output::FunctionToolOutput;
pub use function_output::ToolSearchOutput;
pub use mcp_output::McpToolOutput;
pub use patch_output::ApplyPatchToolOutput;

pub(crate) fn boxed_tool_output<T>(output: T) -> Box<dyn ToolOutput>
where
    T: ToolOutput + 'static,
{
    Box::new(output)
}

pub type SharedTurnDiffTracker = Arc<Mutex<TurnDiffTracker>>;

/// Measure escaped JSON for a tool preview without retaining it or traversing
/// the rest of an oversized candidate. Each caller owns its envelope costs.
pub(crate) fn encoded_size_at_most(value: &impl Serialize, remaining: usize) -> Option<usize> {
    struct SizeWriter(usize);
    impl std::io::Write for SizeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                std::io::Error::from(std::io::ErrorKind::FileTooLarge)
            })?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = SizeWriter(remaining);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(remaining - writer.0)
}

/// Limit visible text before the registry or history can cut it again.
/// A partial final group of four bytes cannot hold a full estimated token.
pub(crate) async fn direct_projection_limit(invocation: &ToolInvocation) -> usize {
    let policy: TruncationPolicy = invocation.step_context.turn.model_info.truncation_policy.into();
    let hard = if matches!(invocation.tool_name.name.as_str(), "exec_command" | "write_stdin" | "read_file") {
        10_000
    } else {
        8_000
    };
    let history = match policy {
        TruncationPolicy::Bytes(bytes) => bytes / codex_utils_string::approx_bytes_for_tokens(1),
        TruncationPolicy::Tokens(tokens) => tokens,
    };
    invocation.step_context.model_output_token_limit(&invocation.session, hard.min(history)).await
}

/// Exact-result owners opt into this check after choosing their final model
/// representation. Never publish ranges/completeness for a packet history
/// would subsequently cut; JS still owns its independent native/display budget.
pub(crate) fn ensure_exact_model_delivery(
    output: &dyn ToolOutput,
    invocation: &ToolInvocation,
) -> Result<(), codex_tools::FunctionCallError> {
    if matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
        return Ok(());
    }
    let item = output.to_response_item(&invocation.call_id, &invocation.payload);
    let payload = match &item {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => output,
        _ => return Ok(()),
    };
    if truncate_function_output_payload(
        payload,
        invocation
            .step_context
            .turn
            .model_info
            .truncation_policy
            .into(),
    ) != *payload
    {
        return Err(codex_tools::FunctionCallError::RespondToModel(
            "Exact selection cannot fit the current model delivery budget. Request fewer or narrower selectors; no complete-range claim was delivered.".into(),
        ));
    }
    Ok(())
}

/// Advertise both shapes without changing the exact observation schema.
pub(crate) fn exact_or_retained_output_schema(observation: JsonValue) -> JsonValue {
    serde_json::json!({"anyOf":[observation,{
        "type":"object","additionalProperties":false,
        "properties":{
            "retained_result":{"const":true},
            "artifact_id":{"type":"string"},
            "canonical_sha256":{"type":"string"},
            "canonical_bytes":{"type":"integer","minimum":1},
            "recovery":{"type":"object"}
        },
        "required":["retained_result","artifact_id","canonical_sha256","canonical_bytes","recovery"]
    }]})
}

/// Preserve an oversized, already completed read rather than recapturing a
/// mutable source. Code Mode still receives the full native JSON and owns its
/// own delivery budget and recovery. A direct receipt is emitted only after
/// exact thread-owned retention succeeds.
pub(crate) async fn deliver_exact_or_retain(
    output: codex_tools::JsonToolOutput,
    invocation: &ToolInvocation,
) -> Result<Box<dyn ToolOutput>, codex_tools::FunctionCallError> {
    if ensure_exact_model_delivery(&output, invocation).is_ok() {
        return Ok(boxed_tool_output(output));
    }
    let canonical = Arc::new(CanonicalToolResult::json(output.value().clone()));
    let artifact = invocation.session
        .create_source_snapshot_artifact(invocation.call_id.clone(), Arc::clone(&canonical), None)
        .await;
    let Some(artifact_id) = artifact.artifact_id().filter(|_| {
        artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty()
    }) else {
        tracing::warn!(error = ?artifact.error, "could not retain an oversized exact tool result");
        return Err(codex_tools::FunctionCallError::RespondToModel(
            "The read completed, but its result did not fit and exact retention was unavailable. No recovery artifact was published.".into(),
        ));
    };
    let receipt = codex_tools::JsonToolOutput::new(serde_json::json!({
        "retained_result": true,
        "artifact_id": artifact_id,
        "canonical_sha256": canonical.sha256,
        "canonical_bytes": canonical.exact_bytes,
        "recovery": {
            "tool": "read_tool_output",
            "arguments": {
                "artifact_id": artifact_id,
                "selectors": [{"kind": "bytes", "start": 0, "end": canonical.exact_bytes}],
                "max_bytes": 2048
            }
        }
    }));
    ensure_exact_model_delivery(&receipt, invocation)?;
    Ok(boxed_tool_output(receipt))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolCallSource {
    Direct,
    CodeMode {
        /// Runtime cell that issued the nested tool request.
        cell_id: String,
        /// Model-visible `functions.exec` call that owns the runtime cell.
        parent_call_id: Option<String>,
        /// Code-mode's per-cell tool invocation id. This is useful for
        /// debugging the JS/runtime bridge, but it is not the Codex tool call id
        /// because the runtime id only needs to be unique within one cell.
        runtime_tool_call_id: String,
        /// Instant the runtime's wrapper timeout fires for this nested call, on
        /// this process's clock.
        ///
        /// A handler that waits should complete cooperatively before it and
        /// return a resumable result, because the wrapper's own expiry drops
        /// the handler's future and no recovery can reach the cell. Every stage
        /// before observation — dispatch, hooks, lock acquisition, startup — is
        /// already charged against it. `None` when the runtime supplied none.
        nested_deadline: Option<std::time::Instant>,
        /// Write-once record of why this call's cancellation token fired.
        ///
        /// Read only when reporting a cancelled call, so a runtime deadline, a
        /// turn shutdown, and a user interrupt stay distinguishable instead of
        /// all reading as "aborted by user".
        cancellation_cause: Option<Arc<codex_code_mode::CancellationCauseCell>>,
    },
}

impl ToolCallSource {
    /// Remaining nested budget, or `None` for a call with no wrapper deadline.
    pub(crate) fn nested_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Direct => None,
            Self::CodeMode {
                nested_deadline, ..
            } => *nested_deadline,
        }
    }

    /// Why this call was cancelled, when an origin recorded it.
    pub(crate) fn cancellation_cause(&self) -> Option<CancellationCause> {
        match self {
            Self::Direct => None,
            Self::CodeMode {
                cancellation_cause, ..
            } => cancellation_cause.as_ref()?.get().cloned(),
        }
    }
}

/// Internal semantic reason a required model-issued tool fixes the turn's
/// outcome. This deliberately remains separate from the public completion
/// enum: transport completion and semantic success are independent contracts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequiredToolTerminalCause {
    Blocked,
    Failure,
}

impl RequiredToolTerminalCause {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Failure => "failed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RequiredToolTerminal {
    pub(crate) call_id: String,
    pub(crate) cause: RequiredToolTerminalCause,
    pub(crate) message: String,
}

#[derive(Clone)]
pub struct ToolInvocation {
    pub session: Arc<Session>,
    pub(crate) step_context: Arc<StepContext>,
    pub cancellation_token: CancellationToken,
    pub tracker: SharedTurnDiffTracker,
    pub call_id: String,
    pub tool_name: ToolName,
    pub source: ToolCallSource,
    pub payload: ToolPayload,
}

/// Text-only projections carry the retry receipt inline. The structured result
/// already has it as `retry`, so embedding it in `text` too would repeat it.
pub(crate) fn failed_patch_text(text: &str, retry: Option<&JsonValue>) -> String {
    match retry {
        Some(receipt) => format!("{text}\nRetained patch retry: {receipt}"),
        None => text.to_string(),
    }
}

/// The shared disposition tag, independent of each owner's retained result shape.
#[derive(Clone, Copy, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandlerDisposition {
    SettledSuccess,
    SettledFailure,
    Unresolved,
}

pub struct AbortedToolOutput {
    pub message: String,
    pub recovery: Option<JsonValue>,
}

impl AbortedToolOutput {
    pub(crate) const STATUS: &'static str = "aborted";

    fn failure(&self) -> ToolFailure {
        use codex_protocol::tool_failure::ToolEffectsState;
        use codex_protocol::tool_failure::ToolExecutionState;
        use serde::Deserialize;

        let mut failure = ToolFailure::new(ToolFailureCode::Cancelled, &self.message);
        if let Some(recovery) = &self.recovery {
            let settlement = &recovery["handler_settlement"];
            // Only string tags are valid. Never promote a missing, unknown or
            // malformed disposition to evidence that execution finished.
            let disposition = settlement.get("disposition")
                .filter(|tag| tag.is_string())
                .and_then(|tag| HandlerDisposition::deserialize(tag).ok());
            failure.execution_state = match disposition {
                Some(HandlerDisposition::SettledSuccess) => ToolExecutionState::Completed,
                Some(HandlerDisposition::SettledFailure) if !settlement["result"].is_null() => {
                    settlement["result"].get("tool_failure")
                        .and_then(|value| ToolFailure::deserialize(value).ok())
                        .map(|failure| failure.execution_state)
                        .unwrap_or(ToolExecutionState::Completed)
                }
                Some(HandlerDisposition::SettledFailure | HandlerDisposition::Unresolved) | None => {
                    failure.execution_state
                }
            };
            failure.effects = match &recovery["effects_state"] {
                tag @ JsonValue::String(_) => ToolEffectsState::deserialize(tag).unwrap_or(ToolEffectsState::Unknown),
                _ => ToolEffectsState::Unknown,
            };
            // Only the cancellation owner certifies a no-effect call safe to
            // reissue; a call refused before admission keeps its explicit false.
            if failure.effects == ToolEffectsState::None && recovery["retry_safe"] == true {
                failure.retry_safe = true;
                failure.safe_next_actions = vec![
                    "This read-only call changed nothing; reissue it if its result is still needed.".into(),
                ];
            }
            // Live operations belong to the typed field that callers inspect;
            // keep the remaining recovery in its original key order.
            let mut details = recovery.clone();
            failure.live_operations = details
                .as_object_mut()
                .and_then(|object| object.shift_remove("live_operations"))
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            failure.details = Some(details);
        }
        failure
    }

    fn rendered(&self) -> String {
        self.failure().model_message()
    }
}

impl ToolOutput for AbortedToolOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        Some(self.failure())
    }

    fn log_preview(&self) -> String {
        telemetry_preview(&self.rendered())
    }

    fn success_for_logging(&self) -> bool {
        false
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        Some(ToolOutputProjectionMetadata {
            outcome: ToolOutputOutcome::Failure,
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: vec![ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                // Recovery remains complete in essential_inline and in the
                // canonical spillable body, not duplicated in the text fragment.
                self.message.clone(),
            )],
            spillable_text: vec![self.rendered().into()],
            // tool_failure.details carries the recovery; do not repeat it.
            essential_inline: serde_json::json!({ "state": Self::STATUS, "tool_failure": self.failure() }),
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "outcome": crate::session::turn_execution::SamplingToolOutcomeKind::RecoverableCancellation.as_str(),
            "tool_failure": self.failure(),
        }))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        match payload {
            ToolPayload::ToolSearch { .. } => CodeModeToolSearchStatus::Aborted
                .response_item(call_id.to_string(), Vec::new(), None),
            _ => function_tool_response(
                call_id,
                payload,
                vec![FunctionCallOutputContentItem::InputText {
                    text: self.rendered(),
                }],
                /*success*/ None,
            ),
        }
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        match payload {
            ToolPayload::ToolSearch { .. } => {
                code_mode_tool_search_result(CodeModeToolSearchStatus::Aborted, Vec::new(), None)
            }
            _ => serde_json::json!({ "status": Self::STATUS, "message": self.message, "tool_failure": self.failure() }),
        }
    }
}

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
    pub reason: ExecObservationReason,
    pub process_exited: bool,
    pub termination_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecObservationReason {
    NoOutputObserved,
}

pub use codex_code_mode::command_outcome::ExecShutdownStatus;

#[derive(Debug, Clone, Copy, serde::Deserialize, Serialize)]
pub(crate) enum ExecOutputEncoding {
    #[serde(rename = "windows-1252")]
    Windows1252,
    #[serde(rename = "utf-16le")]
    Utf16Le,
}

impl ExecOutputEncoding {
    pub(crate) const ALL: [Self; 2] = [Self::Windows1252, Self::Utf16Le];

    fn decode(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Windows1252 => {
                const C1: [char; 32] = [
                    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡',
                    'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
                    '\u{90}', '‘', '’', '“', '”', '•', '–', '—',
                    '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
                ];
                Some(
                    bytes
                        .iter()
                        .map(|&byte| match byte {
                            0x80..=0x9f => C1[usize::from(byte - 0x80)],
                            _ => char::from(byte),
                        })
                        .collect(),
                )
            }
            Self::Utf16Le => {
                if !bytes.len().is_multiple_of(2) {
                    return None;
                }
                char::decode_utf16(
                    bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes),
                )
                .collect::<Result<String, _>>()
                .ok()
            }
        }
    }
}

mod mixed_search;
mod semantic_evidence;
pub(crate) use mixed_search::BoundSearch;
pub(crate) use semantic_evidence::*;

#[derive(Debug, Clone, PartialEq)]
pub struct ExecCommandToolOutput {
    pub(crate) search_scope: Option<Arc<BoundSearch>>,
    pub(crate) environment_receipt: Option<codex_utils_pty::process_observation::ProcessStartSnapshot>,
    /// Bounded process-owned streams, separate from the display projection.
    pub(crate) process_output: Option<Arc<crate::unified_exec::ProcessOutputSnapshot>>,
    /// An exited process was explicitly reported as denied by its executor.
    pub(crate) sandbox_denied: bool,
    pub(crate) error: Option<String>,
    /// Model-declared attribution only; it does not establish successful coverage.
    pub validation: Option<crate::validation::CommandValidation>,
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
    /// Per-receipt presentation opt-in; never inferred from an empty output.
    pub quiet_on_success: bool,
    pub process_id: Option<u32>,
    pub session_capabilities: Option<ExecSessionCapabilities>,
    pub exit_code: Option<i32>,
    /// Whether the process has exited, even if its output pipe is still draining
    /// or the platform did not provide an exit code.
    pub process_exited: bool,
    /// Exit 1 from a classified standalone search means no matches.
    pub search_no_match: bool,
    pub original_token_count: Option<usize>,
    pub hook_command: Option<String>,
    /// Local execution cwd retained for `PostToolUse`, independent of the
    /// collecting turn. An unset cwd keeps the collecting turn's working directory.
    pub tool_cwd: Option<codex_utils_path_uri::PathUri>,
    pub raw_output_artifact: Option<RawOutputArtifact>,
    pub repair_notice: Option<String>,
    pub(crate) validation_receipt_id: Option<String>,
    pub(crate) criterion_evidence: Option<codex_agent_task_store::CriterionEvidenceRef>,
    /// Deferred results already in history that no request has carried yet.
    ///
    /// Carried on every poll while they are pending so an agent waiting on an
    /// unrelated process learns that the answer it deferred has arrived,
    /// instead of polling until its cell's hard deadline.
    pub pending_deferred_completions: Vec<String>,
}

impl ExecCommandToolOutput {
    fn result_outcome(&self) -> Option<CommandResult> {
        if self.sandbox_denied || self.error.is_some() || !self.process_exited || self.process_id.is_some()
            || self.session_capabilities.is_some_and(|caps| caps.shutdown.is_some()) { return None; }
        self.search_scope.as_ref()?.outcome(self.exit_code, self.process_output.as_deref()?)
    }

    fn command_outcome(&self, result: Option<CommandResult>) -> CommandOutcome {
        let shutdown = self.session_capabilities.and_then(|caps| caps.shutdown);
        let search_miss = result == Some(CommandResult::NoMatch) || Self::classified_search_no_match_is_success(
            self.search_no_match && !self.sandbox_denied && shutdown.is_none(),
            self.exit_code,
            self.error.as_deref(),
            self.process_exited,
            self.process_id.is_none(),
            self.process_output.as_deref(),
        );
        CommandOutcome {
            exit: CommandExit::classify(self.exit_code.map(i64::from), search_miss, result),
            result,
            exited: self.process_exited,
            has_handle: self.process_id.is_some(),
            drained: self.output_drained(),
            failure: self.sandbox_denied || self.error.is_some(),
            shutdown,
            pending: !self.pending_deferred_completions.is_empty(),
        }
    }

    pub(crate) fn terminal_success(&self) -> Option<bool> {
        self.command_outcome(self.result_outcome()).success()
    }

    pub(crate) fn search_no_match_is_success(&self) -> bool {
        self.command_outcome(self.result_outcome()).exit == CommandExit::SearchMiss
    }

    pub(crate) fn classified_search_no_match_is_success(
        classified: bool,
        exit_code: Option<i32>,
        error: Option<&str>,
        process_exited: bool,
        output_drained: bool,
        snapshot: Option<&crate::unified_exec::ProcessOutputSnapshot>,
    ) -> bool {
        // PowerShell can map native rg errors to exit 1 too. Classification of
        // the command alone cannot turn its stderr (or lost streams) into a
        // successful empty search. Use the process-owned cumulative evidence.
        classified
            && exit_code == Some(1)
            && error.is_none()
            && process_exited
            && output_drained
            && snapshot
                .is_some_and(|snapshot| snapshot.streams_are_exact && snapshot.stderr.is_empty())
    }

    fn execution_state(&self) -> ExecutionState {
        ExecutionState::observed(self.process_exited, self.process_id.is_some())
    }

    fn output_decoding_notice(&self) -> Option<&'static str> {
        std::str::from_utf8(&self.raw_output).err().map(|_| {
            "Output contained invalid UTF-8 bytes, which were replaced with U+FFFD. The displayed text is not byte-exact."
        })
    }

    fn declared_validation_metadata(&self) -> Option<JsonValue> {
        self.validation
            .as_ref()
            .and_then(|validation| validation.declared.as_ref())
            .map(declared_validation_metadata)
    }
}

pub(crate) fn executor_sandbox_denial_failure() -> ToolFailure {
    // The executor reported a denial after launch. The command may have
    // already performed work, so neither rollback nor retry is established.
    let mut failure = ToolFailure::new(
        ToolFailureCode::PermissionDenied,
        "The local executor reported a sandbox denial.",
    )
    .with_completed_execution();
    failure.details = Some(serde_json::json!({
        "permission_denial": {"source": "executor_sandbox", "scope": "local_process"},
    }));
    failure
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
        "environment_crash: exit code {exit_code} is Windows status 0x{status:08X} {name} ({meaning}): the process crashed rather than reporting a failure."
    ))
}

pub(crate) const QUIET_SUCCESS_SUMMARY: &str =
    "Command completed successfully (exit code 0); output retained for recovery.";

fn function_tool_response(
    call_id: &str,
    payload: &ToolPayload,
    body: Vec<FunctionCallOutputContentItem>,
    success: Option<bool>,
) -> ResponseInputItem {
    let mut body = body;
    let body = if body.len() == 1 {
        match body.pop() {
            Some(FunctionCallOutputContentItem::InputText { text }) => {
                FunctionCallOutputBody::Text(text)
            }
            Some(item) => {
                body.push(item);
                FunctionCallOutputBody::ContentItems(body)
            }
            None => FunctionCallOutputBody::ContentItems(body),
        }
    } else {
        FunctionCallOutputBody::ContentItems(body)
    };

    if matches!(payload, ToolPayload::Custom { .. }) {
        return ResponseInputItem::CustomToolCallOutput {
            call_id: call_id.to_string(),
            name: None,
            output: FunctionCallOutputPayload { body, success },
        };
    }

    ResponseInputItem::FunctionCallOutput {
        call_id: call_id.to_string(),
        output: FunctionCallOutputPayload { body, success },
    }
}

