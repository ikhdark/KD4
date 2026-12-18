use crate::context_manager::truncate_function_output_payload;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::shell_output_summary::ShellOutputSummary;
use crate::tools::shell_output_summary::ShellOutputSummaryOptions;
use crate::tools::shell_output_summary::summarize_shell_output_with_source;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_code_mode::CancellationCause;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::function_call_output_content_items_to_text;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::CanonicalToolResult;
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::ToolName;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolOutputProjectionRange;
use codex_tools::ToolOutputSkipDisposition;
use codex_tools::code_mode_tool_search_result;
use codex_tools::sanitize_original_image_detail;
use codex_tools::telemetry_preview;
use codex_tools::telemetry_preview_body;
use codex_tools::telemetry_preview_json;
use codex_tools::telemetry_preview_text_parts;
use codex_utils_output_truncation::OutputLimitResolution;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::classify_diagnostic;
use codex_utils_output_truncation::formatted_truncate_text;
use codex_utils_output_truncation::formatted_truncate_text_with_line_markers;
use codex_utils_output_truncation::formatted_truncate_text_with_output_limit;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;


pub use codex_tools::ToolOutput;
pub use codex_tools::ToolPayload;

pub(crate) fn boxed_tool_output<T>(output: T) -> Box<dyn ToolOutput>
where
    T: ToolOutput + 'static,
{
    Box::new(output)
}

pub type SharedTurnDiffTracker = Arc<Mutex<TurnDiffTracker>>;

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
    let canonical = CanonicalToolResult::json(output.value().clone());
    let home = invocation.step_context.turn.config.codex_home.as_path();
    let thread_id = invocation.session.thread_id.to_string();
    let artifact = crate::tools::command_output_artifact::create_tool_history_output_artifact(
        home, &thread_id, &canonical,
    )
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

/// Runtime-owned recovery facts. Cancellation never implies rollback or grants
/// permission to replay an effectful request.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub(crate) struct ToolEffectRecovery {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) committed_effects: Vec<JsonValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) uncertain_effects: Vec<String>,
    pub(crate) safe_next_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observed_result: Option<JsonValue>,
}

impl ToolEffectRecovery {
    pub(crate) fn unknown(result: Option<&JsonValue>, error: Option<&str>) -> Self {
        Self {
            committed_effects: Vec::new(),
            uncertain_effects: vec![error.unwrap_or(
                "The runtime has not established which effects committed or stopped."
            ).to_string()],
            safe_next_actions: vec![
                "Inspect retained results and external state; do not replay the request automatically.".into(),
            ],
            observed_result: result.cloned(),
        }
    }

    pub(crate) fn committed(result: JsonValue) -> Self {
        Self {
            committed_effects: vec![result],
            uncertain_effects: Vec::new(),
            safe_next_actions: vec![
                "Reuse the committed result; retry only work explicitly reported as uncommitted."
                    .into(),
            ],
            observed_result: None,
        }
    }
}

/// Linearizes tool admission, ordinary completion, and cancellation. Keeping
/// these transitions in one atomic prevents combinations such as "cancelled
/// before admission" and "handler completed" from being observed together.
#[derive(Debug)]
pub(crate) struct ToolDispatchState {
    state: AtomicU8,
    retains_nested_deadline_attempt: AtomicBool,
    started_attempt: OnceLock<crate::tools::operation_history::OperationAttempt>,
    settlement: OnceLock<ToolDispatchSettlement>,
}

/// Registry-owned evidence for one dispatch. Displayed tool results may carry
/// a copy of this advice, but cannot publish or replace it.
#[derive(Debug)]
pub(crate) struct ToolDispatchSettlement {
    operation_history: JsonValue,
    failure: Option<codex_protocol::tool_failure::ToolFailure>,
    returned_error: bool,
}

impl ToolDispatchSettlement {
    pub(crate) fn operation_history(&self, call_id: &str) -> Option<&JsonValue> {
        let instance = self
            .operation_history
            .pointer("/instance/call_id")
            .and_then(JsonValue::as_str);
        (instance == Some(call_id)).then_some(&self.operation_history)
    }

    pub(crate) fn failure(&self) -> Option<&codex_protocol::tool_failure::ToolFailure> {
        self.failure.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum ToolDispatchPhase {
    WaitingForAdmission = 0,
    Admitted = 1,
    Completed = 2,
    AbortedBeforeAdmission = 3,
    AbortedAfterAdmission = 4,
    AccountingUnconfirmed = 5,
}

// Keep handler entry and abort in the same compare-exchange domain.
const HANDLER_STARTED: u8 = 1 << 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolDispatchAbort {
    BeforeAdmission,
    AfterAdmission,
    AlreadyTerminal,
}

impl ToolDispatchState {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU8::new(ToolDispatchPhase::WaitingForAdmission as u8),
            retains_nested_deadline_attempt: AtomicBool::new(false),
            started_attempt: OnceLock::new(),
            settlement: OnceLock::new(),
        }
    }

    pub(crate) fn record_settlement(
        &self,
        operation_history: JsonValue,
        failure: Option<codex_protocol::tool_failure::ToolFailure>,
        returned_error: bool,
    ) {
        let inserted = self.settlement.set(ToolDispatchSettlement {
            operation_history,
            failure,
            returned_error,
        });
        debug_assert!(inserted.is_ok(), "dispatch settled more than once");
    }

    pub(crate) fn result_settlement(&self) -> Option<&ToolDispatchSettlement> {
        self.settlement(false)
    }

    pub(crate) fn error_settlement(&self) -> Option<&ToolDispatchSettlement> {
        self.settlement(true)
    }

    fn settlement(&self, returned_error: bool) -> Option<&ToolDispatchSettlement> {
        // The cancellation supervisor can deliver a different result, even if
        // its cleanup retained the original registry outcome.
        self.settlement
            .get()
            .filter(|settlement| !self.is_aborted() && settlement.returned_error == returned_error)
    }

    pub(crate) fn try_admit(&self) -> bool {
        self.state
            .compare_exchange(
                ToolDispatchPhase::WaitingForAdmission as u8,
                ToolDispatchPhase::Admitted as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn try_complete(&self) -> bool {
        self.try_finish(ToolDispatchPhase::Completed)
    }

    /// The handler settled, but required accounting did not confirm completion.
    /// This is terminal for cancellation without claiming ordinary completion.
    pub(crate) fn try_accounting_unconfirmed(&self) -> bool {
        self.try_finish(ToolDispatchPhase::AccountingUnconfirmed)
    }

    fn try_finish(&self, phase: ToolDispatchPhase) -> bool {
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current & !HANDLER_STARTED == ToolDispatchPhase::Admitted as u8)
                    .then_some(phase as u8 | (current & HANDLER_STARTED))
            })
            .is_ok()
    }


    pub(crate) fn try_abort(&self) -> ToolDispatchAbort {
        loop {
            let current = self.state.load(Ordering::Acquire);
            let (next, outcome) = match current & !HANDLER_STARTED {
                value if value == ToolDispatchPhase::WaitingForAdmission as u8 => (
                    ToolDispatchPhase::AbortedBeforeAdmission,
                    ToolDispatchAbort::BeforeAdmission,
                ),
                value if value == ToolDispatchPhase::Admitted as u8 => (
                    ToolDispatchPhase::AbortedAfterAdmission,
                    ToolDispatchAbort::AfterAdmission,
                ),
                _ => return ToolDispatchAbort::AlreadyTerminal,
            };
            if self
                .state
                .compare_exchange(
                    current,
                    next as u8 | (current & HANDLER_STARTED),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return outcome;
            }
        }
    }

    pub(crate) fn retain_nested_deadline_attempt(&self) {
        self.retains_nested_deadline_attempt.store(true, Ordering::Release);
    }

    pub(crate) fn try_start_handler(
        &self,
        attempt: &crate::tools::operation_history::OperationAttempt,
    ) -> bool {
        if self.retains_nested_deadline_attempt.load(Ordering::Acquire) {
            // An abort that wins before the phase transition must not use this
            // prepared identity as evidence that the handler was entered.
            let _ = self.started_attempt.set(attempt.clone());
        }
        self.state
            .compare_exchange(
                ToolDispatchPhase::Admitted as u8,
                ToolDispatchPhase::Admitted as u8 | HANDLER_STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn handler_started(&self) -> bool {
        self.state.load(Ordering::Acquire) & HANDLER_STARTED != 0
    }

    pub(crate) fn started_attempt(&self) -> Option<&crate::tools::operation_history::OperationAttempt> {
        self.handler_started().then(|| self.started_attempt.get()).flatten()
    }

    /// A finite nested call whose handler started needs exact
    /// cancellation accounting even if a transport teardown lost its cause.
    pub(crate) fn cancelled_nested_attempt(
        &self,
        cause: Option<CancellationCause>,
    ) -> Option<&crate::tools::operation_history::OperationAttempt> {
        if self.is_aborted()
            && matches!(cause, Some(CancellationCause::NestedDeadline | CancellationCause::RuntimeShutdown))
        {
            self.started_attempt()
        } else {
            None
        }
    }

    pub(crate) fn settled_history(&self, call_id: &str) -> Option<&JsonValue> {
        self.settlement.get()?.operation_history(call_id)
    }

    /// Observe the cancellation owner, not elapsed time or a caller's intent.
    pub(crate) fn execution_observation(&self) -> JsonValue {
        let phase = self.state.load(Ordering::Acquire);
        let handler_started = phase & HANDLER_STARTED != 0;
        let (state, terminal_outcome) = match phase & !HANDLER_STARTED {
            value if value == ToolDispatchPhase::WaitingForAdmission as u8 => ("queued", None),
            value if value == ToolDispatchPhase::Admitted as u8 =>
                (if handler_started { "running" } else { "admitted" }, None),
            value if value == ToolDispatchPhase::Completed as u8 => ("terminal", Some("completed")),
            value if value == ToolDispatchPhase::AccountingUnconfirmed as u8 =>
                ("terminal", Some("accounting_unconfirmed")),
            value if value == ToolDispatchPhase::AbortedBeforeAdmission as u8 =>
                ("terminal", Some("aborted_before_admission")),
            value if value == ToolDispatchPhase::AbortedAfterAdmission as u8 =>
                ("terminal", Some("aborted_after_admission")),
            _ => ("unknown", None),
        };
        serde_json::json!({
            "state": state, "terminal_outcome": terminal_outcome,
            "handler_started": handler_started,
        })
    }

    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self.state.load(Ordering::Acquire) & !HANDLER_STARTED,
            value if value == ToolDispatchPhase::Completed as u8
                || value == ToolDispatchPhase::AccountingUnconfirmed as u8
                || value == ToolDispatchPhase::AbortedBeforeAdmission as u8
                || value == ToolDispatchPhase::AbortedAfterAdmission as u8
        )
    }

    pub(crate) fn is_aborted(&self) -> bool {
        matches!(
            self.state.load(Ordering::Acquire) & !HANDLER_STARTED,
            value if value == ToolDispatchPhase::AbortedBeforeAdmission as u8
                || value == ToolDispatchPhase::AbortedAfterAdmission as u8
        )
    }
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

#[derive(Clone, Debug)]
pub struct McpToolOutput {
    result: CallToolResult,
    tool_input: JsonValue,
    failure: Option<ToolFailure>,
    wall_time: Duration,
    supports_image_input: bool,
    original_image_detail_supported: bool,
    truncation_policy: TruncationPolicy,
    projections: Arc<McpToolOutputProjections>,
    retained_payload: Option<FunctionCallOutputPayload>,
}

#[derive(Debug, Default)]
struct McpToolOutputProjections {
    raw_json: OnceLock<Result<JsonValue, String>>,
    provider_payload: OnceLock<FunctionCallOutputPayload>,
    provider_reduced: OnceLock<bool>,
}

impl ToolOutput for McpToolOutput {
    fn tool_failure(&self) -> Option<ToolFailure> {
        self.failure.clone()
    }

    fn log_preview(&self) -> String {
        let payload = self.provider_payload();
        telemetry_preview_body(&payload.body).unwrap_or_else(|| {
            telemetry_preview_json(&self.result.content)
                .unwrap_or_else(|err| format!("failed to serialize mcp result: {err}"))
        })
    }

    fn success_for_logging(&self) -> bool {
        self.result.success()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.raw_json_projection()
            .ok()
            .cloned()
            .map(|semantic_evidence| {
                if self.result.success() {
                    semantic_evidence_sampling_signal(semantic_evidence)
                } else {
                    semantic_failure_sampling_signal(semantic_evidence)
                }
            })
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let value = self.raw_json_projection().ok()?;
        Some(ToolOutputProjectionMetadata::from_mcp_json(&self.result, value))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.raw_json_projection()
            .ok()
            .cloned()
            .map(CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: self.provider_payload().clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        let mut value = self.raw_json_projection().map_or_else(
            |err| JsonValue::String(format!("failed to serialize mcp result: {err}")),
            Clone::clone,
        );
        if let Some(failure) = &self.failure {
            if let Some(fields) = value.as_object_mut() {
                fields.insert("tool_failure".into(), serde_json::json!(failure));
            } else {
                return serde_json::json!({"output": value, "tool_failure": failure});
            }
        }
        value
    }

    fn post_tool_use_input(&self, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.tool_input.clone())
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        self.raw_json_projection().ok().cloned()
    }
}

impl McpToolOutput {
    /// Storage admission is independent of MCP's typed presentation exemption.
    /// Only reduced direct results need an additional recoverable occurrence.
    pub(crate) async fn retain_reduced_result(
        mut self,
        home: std::path::PathBuf,
        thread_id: String,
        origin: Option<(Arc<Session>, String)>,
    ) -> Self {
        self.provider_payload();
        let reduced = self.projections.provider_reduced.get() == Some(&true);
        if !reduced {
            return self;
        }
        let mut payload = self.provider_payload().clone();
        // This trace counts only the owned text cloned at this boundary; it is
        // disabled by default and collected by the dedicated MCP workload.
        if let (Some((_, call_id)), FunctionCallOutputBody::Text(text)) = (&origin, &payload.body) {
            tracing::trace!(
                target: "codex_mcp_payload_copy",
                call_id = %call_id,
                reduced,
                copied_text_bytes = text.len(),
                "MCP provider payload cloned"
            );
        }
        let notice = match self
            .raw_json_projection()
            .ok()
            .cloned()
            .map(CanonicalToolResult::json)
        {
            Some(canonical) => {
                let artifact =
                    crate::tools::command_output_artifact::create_canonical_output_artifact(
                        &home, &thread_id, &canonical,
                    )
                    .await;
                match artifact.artifact_id().filter(|_| artifact.complete) {
                    Some(id) => {
                        let registered = if let Some((session, call_id)) = origin {
                            session.try_register_tool_artifact_origin(
                                id.clone(), call_id, canonical.exact_bytes, canonical.sha256.clone(),
                            ).await.is_ok()
                        } else { true };
                        if registered { serde_json::json!({
                        "completeness":"preview", "retention_status":"retained", "artifact_id":id,
                        "canonical_sha256":canonical.sha256, "canonical_bytes":canonical.exact_bytes,
                        "recovery":{"tool":"read_tool_output","arguments":{
                            "artifact_id":id,"selectors":[{"kind":"json_pointer","pointer":""}]}}
                        }).to_string() } else {
                            "Original MCP result retention unavailable: recovery ownership could not be registered; do not repeat an effectful call.".into()
                        }
                    },
                    None => "Original MCP result retention unavailable; do not repeat an effectful call merely to recover its response.".into(),
                }
            }
            None => {
                "Original MCP result retention unavailable: canonical serialization failed.".into()
            }
        };
        // The old provider allowance was 1.2x history's cap, so an appended
        // receipt could itself be cut. Reserve it before reducing the body.
        let budget = self.truncation_policy.byte_budget();
        let notice = if notice.len() <= budget {
            notice
        } else {
            "MCP recovery unavailable within this delivery budget; do not rerun an effectful call."
                .to_string()
        };
        let notice = &notice[..notice.floor_char_boundary(budget)];
        let notice_cost = if matches!(self.truncation_policy, TruncationPolicy::Tokens(_)) {
            notice.len().div_ceil(4).saturating_mul(4)
        } else {
            notice.len()
        };
        let remaining = budget.saturating_sub(notice_cost.saturating_add(1));
        payload = truncate_function_output_payload(&payload, TruncationPolicy::Bytes(remaining));
        match &mut payload.body {
            FunctionCallOutputBody::Text(text) => {
                // The byte truncator adds a marker outside its source budget.
                // Remove only that display overflow, never canonical bytes.
                text.truncate(text.floor_char_boundary(remaining));
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(notice);
            }
            FunctionCallOutputBody::ContentItems(items) => {
                let mut left = remaining;
                for item in items.iter_mut() {
                    if let FunctionCallOutputContentItem::InputText { text } = item {
                        text.truncate(text.floor_char_boundary(left));
                        let cost = if matches!(self.truncation_policy, TruncationPolicy::Tokens(_))
                        {
                            text.len().div_ceil(4).saturating_mul(4)
                        } else {
                            text.len()
                        };
                        left = left.saturating_sub(cost);
                    }
                }
                items.retain(|item| !matches!(item, FunctionCallOutputContentItem::InputText { text } if text.is_empty()));
                items.push(FunctionCallOutputContentItem::InputText {
                    text: notice.to_string(),
                });
            }
        }
        self.retained_payload = Some(payload);
        self
    }

    pub(crate) fn new(
        result: CallToolResult,
        tool_input: JsonValue,
        wall_time: Duration,
        supports_image_input: bool,
        original_image_detail_supported: bool,
        truncation_policy: TruncationPolicy,
    ) -> Self {
        Self {
            result,
            tool_input,
            wall_time,
            supports_image_input,
            original_image_detail_supported,
            truncation_policy,
            failure: None,
            projections: Arc::new(McpToolOutputProjections::default()),
            retained_payload: None,
        }
    }

    pub(crate) fn with_owner_failure(mut self, failure: Option<ToolFailure>) -> Self {
        self.failure = failure;
        self
    }

    fn raw_json_projection(&self) -> Result<&JsonValue, &str> {
        match self
            .projections
            .raw_json
            .get_or_init(|| serde_json::to_value(&self.result).map_err(|err| err.to_string()))
        {
            Ok(value) => Ok(value),
            Err(error) => Err(error),
        }
    }

    fn provider_payload(&self) -> &FunctionCallOutputPayload {
        if let Some(payload) = &self.retained_payload {
            return payload;
        }
        self.projections
            .provider_payload
            .get_or_init(|| self.build_provider_payload())
    }

    fn build_provider_payload(&self) -> FunctionCallOutputPayload {
        let mut payload = self.result.as_function_call_output_payload();
        let mut omitted = false;
        if let Some(items) = payload.content_items_mut() {
            // Images and opaque blocks are indivisible and are not counted by
            // the text truncator. Bound their count and encoded transport
            // footprint separately so usable images aren't charged as text.
            const MAX_NON_TEXT_ITEMS: usize = 16;
            const MAX_NON_TEXT_BYTES: usize = 16 * 1024 * 1024;
            let mut items_left = MAX_NON_TEXT_ITEMS;
            let mut bytes_left = MAX_NON_TEXT_BYTES;
            let mut told_about_image_support = false;
            items.retain_mut(|item| {
                let bytes = match item {
                    FunctionCallOutputContentItem::InputText { .. } => return true,
                    FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                        if !self.supports_image_input {
                            omitted = true;
                            if told_about_image_support {
                                return false;
                            }
                            told_about_image_support = true;
                            *item = FunctionCallOutputContentItem::InputText {
                                text: "<image content omitted because you do not support image input>"
                                    .into(),
                            };
                            return true;
                        }
                        image_url.len()
                    }
                    FunctionCallOutputContentItem::EncryptedContent { encrypted_content } => {
                        encrypted_content.len()
                    }
                };
                if items_left == 0 || bytes > bytes_left {
                    omitted = true;
                    return false;
                }
                items_left -= 1;
                bytes_left -= bytes;
                true
            });
            sanitize_original_image_detail(self.original_image_detail_supported, items);
        }

        let wall_time_seconds = self.wall_time.as_secs_f64();
        let header = format!("Wall time: {wall_time_seconds:.4} seconds\nOutput:");

        match &mut payload.body {
            FunctionCallOutputBody::Text(text) => {
                if text.is_empty() {
                    *text = header;
                } else {
                    *text = format!("{header}\n{text}");
                }
            }
            FunctionCallOutputBody::ContentItems(items) => {
                items.insert(0, FunctionCallOutputContentItem::InputText { text: header });
            }
        }

        // This is the context-injection form, so keep it aligned with the
        // function-call output truncation that conversation history already
        // applies. Code-mode consumers still get the raw `CallToolResult`.
        //
        // The text is serialized again inside the Responses payload, so allow
        // a small buffer for JSON escaping and wrapper overhead.
        let bounded = truncate_function_output_payload(&payload, self.truncation_policy * 1.2);
        // The provider's escaping allowance is larger than history's policy.
        // Retention is also required in that gap, even if this first projection
        // happened to fit. The second check sees only the already bounded body.
        let reduced = omitted || self.result.has_omitted_binary_content()
            || bounded != payload
            || truncate_function_output_payload(&bounded, self.truncation_policy) != bounded;
        let _ = self.projections.provider_reduced.set(reduced);
        bounded
    }

}

#[derive(Clone)]
pub struct ToolSearchOutput {
    pub search_complete: bool,
    pub tools: Vec<JsonValue>,
    pub omitted_result_count: usize,
    pub activated_omitted_tools: Vec<String>,
    pub unactivated_matches: Vec<String>,
    pub unmatched_identifiers: Vec<String>,
    pub exact_name_ambiguity: Option<JsonValue>,
}

impl ToolOutput for ToolSearchOutput {
    fn log_preview(&self) -> String {
        telemetry_preview_json(&self.tools)
            .unwrap_or_else(|err| format!("failed to serialize tool_search output: {err}"))
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::ToolSearchOutput {
            call_id: call_id.to_string(),
            status: if self.search_complete {
                "completed".to_string()
            } else {
                "incomplete".to_string()
            },
            execution: "client".to_string(),
            tools: self.tools.clone(),
            omitted_result_count: Some(self.omitted_result_count),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        let status = if self.search_complete {
            CodeModeToolSearchStatus::Completed
        } else {
            CodeModeToolSearchStatus::Incomplete
        };
        let mut result = code_mode_tool_search_result(
            status,
            self.tools.clone(),
            Some(self.omitted_result_count),
        );
        if !self.activated_omitted_tools.is_empty() {
            result["activated_omitted_tools"] = serde_json::json!(self.activated_omitted_tools);
            result["resolution"] = serde_json::json!({"helper":"resolve_tool", "argument":"exact activated_omitted_tools name"});
        }
        if !self.unactivated_matches.is_empty() {
            result["unactivated_matches"] = serde_json::json!(self.unactivated_matches);
        }
        if !self.unmatched_identifiers.is_empty() {
            result["unmatched_identifiers"] = serde_json::json!(self.unmatched_identifiers);
        }
        if let Some(ambiguity) = &self.exact_name_ambiguity {
            result["exact_name_ambiguity"] = ambiguity.clone();
        }
        result
    }
}

pub struct FunctionToolOutput {
    /// Control and recovery information that must survive output projection.
    pub essential_inline: serde_json::Map<String, JsonValue>,
    pub body: Vec<FunctionCallOutputContentItem>,
    /// Complete provider result used only for canonical artifact admission when
    /// `body` is a bounded model-facing projection.
    pub canonical_body: Option<Vec<FunctionCallOutputContentItem>>,
    pub success: Option<bool>,
    pub outcome: Option<ToolOutputOutcome>,
    pub post_tool_use_response: Option<JsonValue>,
    /// Private signal consumed by the request-local turn execution control. This is
    /// never included in the model-facing tool result or public protocol.
    pub sampling_request_signal: Option<JsonValue>,
    pub deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    pub deterministic_continuation_owner_key: Option<String>,
    pub skip_disposition: Option<ToolOutputSkipDisposition>,
}


impl FunctionToolOutput {
    pub fn from_text(text: String, success: Option<bool>) -> Self {
        Self {
            essential_inline: Default::default(),
            body: vec![FunctionCallOutputContentItem::InputText { text }],
            canonical_body: None,
            success,
            outcome: None,
            post_tool_use_response: None,
            sampling_request_signal: None,
            deterministic_continuation_receipts: Vec::new(),
            deterministic_continuation_owner_key: None,
            skip_disposition: None,
        }
    }

    pub fn from_content(
        content: Vec<FunctionCallOutputContentItem>,
        success: Option<bool>,
    ) -> Self {
        Self {
            essential_inline: Default::default(),
            body: content,
            canonical_body: None,
            success,
            outcome: None,
            post_tool_use_response: None,
            sampling_request_signal: None,
            deterministic_continuation_receipts: Vec::new(),
            deterministic_continuation_owner_key: None,
            skip_disposition: None,
        }
    }

    pub(crate) fn with_sampling_request_signal(mut self, signal: JsonValue) -> Self {
        self.sampling_request_signal = Some(signal);
        self
    }

    pub(crate) fn with_canonical_body(
        mut self,
        content: Vec<FunctionCallOutputContentItem>,
    ) -> Self {
        self.canonical_body = Some(content);
        self
    }

    pub(crate) fn with_deterministic_continuation_receipt(
        mut self,
        receipt: TurnTimingDeterministicContinuationReceipt,
    ) -> Self {
        self.deterministic_continuation_receipts.push(receipt);
        self
    }

    pub(crate) fn with_deterministic_continuation_owner_key(mut self, owner_key: String) -> Self {
        self.deterministic_continuation_owner_key = Some(owner_key);
        self
    }

    pub(crate) fn with_skip_disposition(mut self, disposition: ToolOutputSkipDisposition) -> Self {
        self.outcome = Some(ToolOutputOutcome::Skipped);
        self.success = None;
        self.skip_disposition = Some(disposition);
        self
    }

    pub(crate) fn with_outcome(mut self, outcome: ToolOutputOutcome) -> Self {
        self.outcome = Some(outcome);
        self.success = match outcome {
            ToolOutputOutcome::Success => Some(true),
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => Some(false),
            ToolOutputOutcome::Yielded | ToolOutputOutcome::Skipped => None,
        };
        self
    }

    pub fn into_text(self) -> String {
        function_call_output_content_items_to_text(&self.body).unwrap_or_default()
    }
}

impl ToolOutput for FunctionToolOutput {

    fn log_preview(&self) -> String {
        telemetry_preview_text_parts(self.body.iter().filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
            _ => None,
        }))
        .unwrap_or_default()
    }

    fn success_for_logging(&self) -> bool {
        matches!(
            self.outcome_for_logging(),
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
        )
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        if self.skip_disposition.is_some() {
            ToolOutputOutcome::Skipped
        } else if let Some(outcome) = self.outcome {
            outcome
        } else if self.success.unwrap_or(false) {
            ToolOutputOutcome::Success
        } else {
            ToolOutputOutcome::Failure
        }
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        if self.outcome_for_logging() == ToolOutputOutcome::Skipped {
            ToolOutputOutcomeContext::skipped(self.skip_disposition)
        } else {
            ToolOutputOutcomeContext::new(self.outcome_for_logging())
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.sampling_request_signal.clone()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.deterministic_continuation_receipts.clone()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.deterministic_continuation_owner_key.clone()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {

        let model_success = if self.outcome.is_some() || self.skip_disposition.is_some() {
            Some(self.outcome_for_logging() == ToolOutputOutcome::Success)
        } else {
            self.success
        };
        Some(ToolOutputProjectionMetadata {
            outcome: self.outcome_for_logging(),
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            spillable_text: self
                .canonical_body
                .as_ref()
                .unwrap_or(&self.body)
                .iter()
                .filter_map(|item| match item {
                    FunctionCallOutputContentItem::InputText { text } => Some(text.as_str().into()),
                    FunctionCallOutputContentItem::InputImage { .. }
                    | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
                })
                .collect(),
            essential_inline: {
                let mut essential = self.essential_inline.clone();
                essential.insert("success".to_string(), serde_json::json!(model_success));
                JsonValue::Object(essential)
            },
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let canonical_body = self.canonical_body.as_ref().unwrap_or(&self.body);
        match canonical_body.as_slice() {
            items
                if items.iter().all(|item| {
                    matches!(item, FunctionCallOutputContentItem::InputText { .. })
                }) =>
            {
                // Keep real line boundaries when command-state receipts or hook
                // feedback add text items. JSON-encoding the combined string
                // makes line/search recovery see an escaped one-line wrapper.
                Some(CanonicalToolResult::text(
                    items
                        .iter()
                        .filter_map(|item| match item {
                            FunctionCallOutputContentItem::InputText { text } => {
                                Some(text.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
            // Display conversion intentionally flattens modalities. Recovery
            // must retain item boundaries, image detail and opaque content.
            _ => Some(CanonicalToolResult::json(serde_json::json!(canonical_body))),
        }
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let success = if self.outcome.is_some() || self.skip_disposition.is_some() {
            Some(self.outcome_for_logging() == ToolOutputOutcome::Success)
        } else {
            self.success
        };
        let body = if !self.essential_inline.is_empty()
            && self
                .body
                .iter()
                .all(|item| matches!(item, FunctionCallOutputContentItem::InputText { .. }))
        {
            vec![FunctionCallOutputContentItem::InputText {
                text: function_call_output_content_items_to_text(&self.body).unwrap_or_default(),
            }]
        } else {
            self.body.clone()
        };
        function_tool_response(call_id, payload, body, success)
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        self.post_tool_use_response.clone()
    }
}

/// Adds host-owned provenance without changing the produced content, model
/// response, or canonical artifact for a failed function tool.
pub(crate) struct FunctionToolFailureOutput {
    pub(crate) output: FunctionToolOutput,
    pub(crate) failure: ToolFailure,
}

impl ToolOutput for FunctionToolFailureOutput {
    fn tool_failure(&self) -> Option<ToolFailure> {
        Some(self.failure.clone())
    }

    fn log_preview(&self) -> String {
        self.output.log_preview()
    }

    fn success_for_logging(&self) -> bool {
        self.output.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.output.outcome_for_logging()
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        self.output.outcome_context()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.output.sampling_request_signal()
    }

    fn deterministic_continuation_receipts(&self) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.output.deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.output.deterministic_continuation_owner_key()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        self.output.projection_metadata()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.output.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.output.to_response_item(call_id, payload)
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<JsonValue> {
        self.output.post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        serde_json::json!({
            "output": self.output.code_mode_result(payload),
            "tool_failure": self.failure,
        })
    }
}

pub struct ApplyPatchToolOutput {
    pub text: String,
    pub success: bool,
    pub operation_id: String,
    pub outcome: &'static str,
    pub changes: Vec<JsonValue>,
    pub manifest: Vec<codex_apply_patch::PatchManifestEntry>,
    pub changes_exact: bool,
    pub environment_id: Option<String>,
    pub retry: Option<JsonValue>,
    pub diagnostics: Vec<JsonValue>,
    pub tool_failure: Option<codex_protocol::tool_failure::ToolFailure>,

}

/// Text-only projections carry the retry receipt inline. The structured result
/// already has it as `retry`, so embedding it in `text` too would repeat it.
pub(crate) fn failed_patch_text(text: &str, retry: Option<&JsonValue>) -> String {
    match retry {
        Some(receipt) => format!("{text}\nRetained patch retry: {receipt}"),
        None => text.to_string(),
    }
}

struct PatchDiffDisplay {
    limit: usize,
    bytes: usize,
    prefix: String,
}

impl PatchDiffDisplay {
    fn new(limit: usize) -> Self {
        Self { limit, bytes: 0, prefix: String::new() }
    }
}

impl std::fmt::Write for PatchDiffDisplay {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if self.prefix.len() == self.bytes && self.bytes < self.limit {
            let end = text.floor_char_boundary(text.len().min(self.limit - self.bytes));
            self.prefix.push_str(&text[..end]);
        }
        self.bytes = self.bytes.saturating_add(text.len());
        Ok(())
    }
}

impl ApplyPatchToolOutput {
    pub(crate) fn from_delta(
        text: String,
        success: bool,
        delta: &codex_apply_patch::AppliedPatchDelta,
        operation_id: String,
        environment_id: Option<String>,
    ) -> Self {
        use codex_apply_patch::AppliedPatchFileChange;
        let mut diagnostics = Vec::new();
        // The fourth member retains the display diff when it compares exactly
        // this entry's before/after pair, so added-line diagnostics reuse it.
        let mut syntax_changes = std::collections::BTreeMap::<
            std::path::PathBuf,
            (&std::path::Path, &str, &str, Option<similar::TextDiff<'_, '_, str>>),
        >::new();
        let mut remaining_diff_bytes = 32 * 1024usize;
        // Independent cap: exact change coordinates never displace the existing
        // context-bearing headers or count as a full diff when truncated.
        let mut remaining_changed_bytes = 8 * 1024usize;
        let changes = delta
            .changes()
            .iter()
            .map(|applied| {
                let (old, new, diagnostic_path) = match &applied.change {
                    AppliedPatchFileChange::Add {
                        content,
                        overwritten_content,
                    } => (
                        overwritten_content.as_deref().unwrap_or(""),
                        content.as_str(),
                        &applied.path,
                    ),
                    AppliedPatchFileChange::Update {
                        old_content,
                        new_content,
                        move_path,
                        ..
                    } => (
                        old_content.as_str(),
                        new_content.as_str(),
                        move_path.as_ref().unwrap_or(&applied.path),
                    ),
                    AppliedPatchFileChange::Delete { content } => {
                        (content.as_str(), "", &applied.path)
                    }
                };
                let baseline = syntax_changes.remove(applied.path.as_path());
                let mut display_diff_is_diagnostic_diff = false;
                if !matches!(&applied.change, AppliedPatchFileChange::Delete { .. }) {
                    // Without an earlier section for this path, the diagnostic
                    // pair is exactly this change's old/new text.
                    display_diff_is_diagnostic_diff = baseline.is_none();
                    let (before_path, before, _, _) =
                        baseline.unwrap_or((applied.path.as_path(), old, new, None));
                    syntax_changes
                        .insert(diagnostic_path.to_path_buf(), (before_path, before, new, None));
                }
                let (kind, move_path) = match &applied.change {
                    AppliedPatchFileChange::Add { .. } => ("add", None),
                    AppliedPatchFileChange::Delete { .. } => ("delete", None),
                    AppliedPatchFileChange::Update { move_path, .. } => {
                        ("update", move_path.as_ref())
                    }
                };
                // Successful known additions already appear in the submitted
                // patch. Add-overwrites retain the diff of displaced content.
                if success
                    && delta.is_exact()
                    && matches!(
                        &applied.change,
                        AppliedPatchFileChange::Add {
                            overwritten_content: None,
                            ..
                        }
                    )
                {
                    return serde_json::json!({
                        "path": applied.path, "kind": kind, "move_path": move_path,
                        "outcome": "committed",
                        "write_receipt": applied.write_receipt,
                    });
                }
                let diff = similar::TextDiff::from_lines(old, new);
                // Hunk +coordinates refer to the committed post-edit source,
                // not the proposed patch or a later filesystem read.
                let headers_only = success && delta.is_exact() && kind == "update";
                let mut unified = diff.unified_diff();
                unified.context_radius(3);
                let limit = remaining_diff_bytes.min(8 * 1024);
                let mut rendered = PatchDiffDisplay::new(limit);
                use std::fmt::Write as _;
                let mut changed = PatchDiffDisplay::new(remaining_changed_bytes);
                if headers_only {
                    for hunk in unified.iter_hunks() {
                        let _ = writeln!(rendered, "{}", hunk.header());
                        // Use the same LF-framed ops as the published diff. Equal
                        // lines separate independent changes within a single hunk.
                        if changed.bytes <= changed.limit {
                            for block in hunk.ops().split(|op| matches!(op, similar::DiffOp::Equal { .. })) {
                                if !block.is_empty() {
                                    let _ = writeln!(changed, "{}", similar::udiff::UnifiedHunkHeader::new(block));
                                }
                            }
                        }
                    }
                } else {
                    // Count the canonical text even beyond the display budget,
                    // without allocating an unbounded discarded string.
                    let _ = write!(rendered, "{unified}");
                }
                remaining_diff_bytes -= rendered.prefix.len();
                let mut change = serde_json::json!({
                    "path": applied.path, "kind": kind, "move_path": move_path,
                    "canonical_uri": applied.path_uri().to_string(),
                    "outcome": "committed",
                    "write_receipt": applied.write_receipt,
                    "diff_complete": rendered.prefix.len() == rendered.bytes,
                    "diff_bytes": rendered.bytes,
                    "unified_diff": rendered.prefix,
                });
                if headers_only {
                    change["diff_format"] = "hunk_headers".into();
                    if changed.bytes == changed.prefix.len() && changed.bytes != 0 {
                        remaining_changed_bytes -= changed.bytes;
                        change["changed_headers"] = changed.prefix.into();
                    }
                }
                if let AppliedPatchFileChange::Update {
                    move_path: Some(_),
                    overwritten_move_content,
                    ..
                } = &applied.change
                {
                    change["destination_replaced"] = overwritten_move_content.is_some().into();
                    if let Some(before) = overwritten_move_content {
                        use sha2::Digest;
                        change["destination_before_sha256"] =
                            hex::encode(sha2::Sha256::digest(before.as_bytes())).into();
                        change["destination_before_bytes"] = before.len().into();
                        // Canonical/Code Mode retain the exact displaced bytes,
                        // including an identical occupied destination and CRLF.
                        change["overwritten_move_content"] = before.clone().into();
                    }
                }
                if display_diff_is_diagnostic_diff
                    && let Some(entry) = syntax_changes.get_mut(diagnostic_path.as_path())
                {
                    entry.3 = Some(diff);
                }
                change
            })
            .collect();
        // Repeated sections can break and then repair one file. Compare its
        // original preimage to its final committed bytes, not intermediate writes.
        let syntax_deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let mut syntax_budget_reported = false;
        for (path, (before_path, before, after, display_diff)) in syntax_changes {
            let diff =
                display_diff.unwrap_or_else(|| similar::TextDiff::from_lines(before, after));
        for change in diff.iter_all_changes() {
            if change.tag() != similar::ChangeTag::Insert {
                continue;
            }
            let text = change.value().trim_end_matches(['\r', '\n']);
            let mut kinds = Vec::new();
            if text.ends_with([' ', '\t']) {
                kinds.push("trailing_whitespace");
            }
            let indentation =
                &text[..text.len() - text.trim_start_matches([' ', '\t']).len()];
            if indentation.contains(" \t") {
                kinds.push("space_before_tab");
            }
            if ["<<<<<<<", "=======", ">>>>>>>", "|||||||"]
                .iter()
                .any(|marker| {
                    text.strip_prefix(marker).is_some_and(|rest| {
                        rest.is_empty() || rest.starts_with(char::is_whitespace)
                    })
                })
            {
                kinds.push("conflict_marker");
            }
            for kind in kinds {
                diagnostics.push(serde_json::json!({
                    "path": path, "line": change.new_index().unwrap_or(0) + 1,
                    "kind": kind,
                }));
            }
        }
            if let Some(warning) = crate::tools::handlers::syntax_regression(
                &before_path.to_string_lossy(),
                &path.to_string_lossy(),
                before,
                after,
                syntax_deadline,
                &mut syntax_budget_reported,
            ) {
                diagnostics.push(warning);
            }
        }
        Self {
            text,
            success,
            operation_id,
            // Filesystem effects are independent of call success: a failed
            // suffix can leave a committed prefix, and uncertainty wins even
            // when the executor returned success. Never infer atomicity.
            outcome: if !delta.is_exact() {
                "unknown"
            } else if !delta.is_empty() {
                "committed"
            } else if success {
                "unchanged"
            } else {
                "failed"
            },
            changes,
            manifest: delta.manifest(),
            changes_exact: delta.is_exact(),
            environment_id,
            retry: None,
            diagnostics,
            tool_failure: None,

        }
    }

    pub(crate) fn with_retry(mut self, retry: Option<JsonValue>) -> Self {
        self.retry = retry;
        self
    }

    pub(crate) fn with_failure(mut self, failure: codex_protocol::tool_failure::ToolFailure) -> Self {
        self.tool_failure = Some(failure);
        self
    }

    pub(crate) fn failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        use codex_protocol::tool_failure::{ToolEffectsState, ToolFailure, ToolFailureCode};
        if self.success && self.changes_exact { return None; }
        let mut failure = self.tool_failure.clone().unwrap_or_else(||
            ToolFailure::new(ToolFailureCode::Failed, "Patch failed; inspect the retained diagnostic and change receipt."));
        failure.retry_safe = false;
        failure.effects = if !self.changes_exact {
            // The cause remains in the existing details, but uncertainty wins
            // over an otherwise correctable input classification.
            let cause_code = failure.code;
            failure.code = ToolFailureCode::UncertainEffects;
            failure.details.get_or_insert_with(|| serde_json::json!({}))["cause_code"] = serde_json::json!(cause_code);
            failure.safe_next_actions.insert(0, "Inspect the committed receipt and current files; additional changes may be unreported. Do not replay the patch.".into());
            ToolEffectsState::Unknown
        } else if self.changes.is_empty() { ToolEffectsState::None } else {
            failure.safe_next_actions.insert(0, "Preserve the reported committed changes; reconcile and submit only the unfinished suffix.".into());
            ToolEffectsState::Reported
        };
        if !self.changes.is_empty() {
            failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
        } else if !self.changes_exact {
            failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Unknown;
        }
        Some(failure)
    }



    pub(crate) fn with_patch_mismatch(
        mut self,
        mismatch: Option<&codex_apply_patch::PatchContextMismatch>,
    ) -> Self {
        if let Some(mismatch) = mismatch {
            self.diagnostics.push(serde_json::json!(mismatch));
        }
        self
    }

    fn diagnostic_display(&self) -> JsonValue {
        let mut counts = std::collections::BTreeMap::<&str, usize>::new();
        let mut sample = Vec::new();
        let mut sample_bytes = 0;
        let mut essential = Vec::new();
        for diagnostic in &self.diagnostics {
            match diagnostic["kind"].as_str() {
                Some(
                    kind @ ("trailing_whitespace" | "space_before_tab" | "conflict_marker"
                    | "syntax_regression" | "syntax_check_skipped" | "javascript_fragment_syntax"),
                ) => {
                    *counts.entry(kind).or_default() += 1;
                    if sample.len() < 8 && sample_bytes < 2048 {
                        let bytes = diagnostic.to_string().len();
                        if bytes <= 2048 - sample_bytes {
                            sample.push(diagnostic.clone());
                            sample_bytes += bytes;
                        }
                    }
                }
                // Current-source conflict evidence is not an advisory sample.
                _ => essential.push(diagnostic.clone()),
            }
        }
        let count: usize = counts.values().sum();
        serde_json::json!({
            "advisory_count": count, "counts_by_kind": counts,
            "sample_complete": sample.len() == count, "sample": sample,
            "diagnostics": essential, "recovery_json_pointer": "/diagnostics",
        })
    }

    pub(crate) fn model_text(&self) -> String {
        self.model_text_with_diagnostics(true)
    }

    fn model_text_with_diagnostics(&self, include_diagnostics: bool) -> String {
        let mut text = if self.success {
            if self.outcome == "unchanged" {
                "Success. unchanged: no file bytes were written.".to_string()
            } else if self.outcome == "unknown" {
                let message = "Patch completed with unknown filesystem effects; inspect the affected files.";
                if self.diagnostics.is_empty() || !include_diagnostics {
                    message.to_string()
                } else {
                    format!(
                        "{message} Advisory patch diagnostics: {}",
                        self.diagnostic_display()
                    )
                }
            } else if self.diagnostics.is_empty() || !include_diagnostics {
                "Success. Updated the files.".to_string()
            } else {
                format!(
                    "Success. Updated the files. Advisory patch diagnostics: {}",
                    self.diagnostic_display()
                )
            }
        } else {
            failed_patch_text(&self.text, self.retry.as_ref())
        };
        if let Some(failure) = self.failure() {
            text.push_str(&format!("\n{}", failure.model_message()));
        }
        text.push_str(&format!("\nOperation: {} ({}).", self.operation_id, self.outcome));
        text.push_str("\nPublication is per file, not multi-file atomic; rollback is best-effort.");
        if !self.manifest.is_empty() {
            text.push_str(&format!("\nChange manifest: {}", serde_json::json!(self.manifest)));
        }
        // Failure text already renders typed mismatch evidence; add only
        // advisories about changes that remain committed.
        if !self.success && include_diagnostics {
            let mut display = self.diagnostic_display();
            if display["advisory_count"].as_u64().is_some_and(|count| count > 0)
                && let Some(fields) = display.as_object_mut()
            {
                fields.remove("diagnostics");
                text.push_str(&format!("\nAdvisory patch diagnostics: {display}"));
            }
        }
        if !self.changes_exact {
            text.push_str(
                "\nchanges_exact=false: the committed change inventory is incomplete or uncertain.",
            );
        }

        if !self.changes.is_empty() {
            text.push_str("\nApplied changes (unified hunk +ranges are post-edit line numbers): ");
            let changes = self
                .changes
                .iter()
                .cloned()
                .map(|mut change| {
                    if let Some(fields) = change.as_object_mut()
                        && fields.remove("overwritten_move_content").is_some()
                    {
                        fields.insert(
                            "destination_recovery_json_pointer".into(),
                            "/changes".into(),
                        );
                    }
                    change
                })
                .collect::<Vec<_>>();
            text.push_str(&serde_json::json!(changes).to_string());
        }
        text
    }

    pub(crate) fn structured_result(&self) -> JsonValue {
        let mut result = serde_json::json!({
            "success": self.success,
            "operation_id": self.operation_id,
            "outcome": self.outcome,
            "multi_file_atomic": false,
            "text": self.text,
            "changes": self.changes,
            "manifest": self.manifest,
            "changes_exact": self.changes_exact,
            "environment_id": self.environment_id,
            "diagnostics": self.diagnostics,
        });
        if let Some(retry) = &self.retry {
            result["retry"] = retry.clone();
        }
        if let Some(failure) = self.failure() {
            result["tool_failure"] = serde_json::json!(failure);
        }

        result
    }
}

impl ToolOutput for ApplyPatchToolOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        self.failure()
    }

    fn requires_canonical_artifact(&self) -> bool {
        !self.diagnostics.is_empty()
            || self
                .changes
                .iter()
                .any(|change| change.get("overwritten_move_content").is_some())
    }

    fn code_mode_failure_is_error(&self) -> bool {
        // Patch failures are structured results so JavaScript can inspect the
        // applied delta and repair a retained patch without losing its receipt.
        false
    }

    fn log_preview(&self) -> String {
        telemetry_preview(&self.text)
    }

    fn success_for_logging(&self) -> bool {
        self.success
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.structured_result()))
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        Some(ToolOutputProjectionMetadata {
            outcome: if self.success {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            },
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            // The projection's essential fields already retain the complete
            // diagnostic display. Do not repeat that JSON inside selected text.
            spillable_text: vec![self.model_text_with_diagnostics(false).into()],
            essential_inline: serde_json::json!({
                "success": self.success,
                "operation_id": self.operation_id,
                "outcome": self.outcome,
                "multi_file_atomic": false,
                "changes_count": self.changes.len(),
                "manifest_count": self.manifest.len(),
                "manifest_recovery_json_pointer": "/manifest",
                "changes_exact": self.changes_exact,
                "environment_id": self.environment_id,
                "retry": self.retry,
                "diagnostics": self.diagnostic_display(),
                "tool_failure": self.failure(),
            }),
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            // Canonical JSON indexes every change automatically when spilled.
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        function_tool_response(
            call_id,
            payload,
            vec![FunctionCallOutputContentItem::InputText {
                text: self.model_text(),
            }],
            Some(self.success),
        )
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.structured_result())
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.structured_result()
    }
}

pub struct AbortedToolOutput {
    pub message: String,
    pub recovery: Option<JsonValue>,
}

impl AbortedToolOutput {
    fn failure(&self) -> codex_protocol::tool_failure::ToolFailure {
        use codex_protocol::tool_failure::ToolEffectsState;
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;
        let mut failure = ToolFailure::new(ToolFailureCode::Cancelled, &self.message);
        if let Some(recovery) = &self.recovery {
            let settlement = &recovery["handler_settlement"];
            if settlement["disposition"] == "settled_success" {
                failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
            } else if settlement["disposition"] == "settled_failure"
                && let Some(result) = settlement.get("result").filter(|result| !result.is_null())
            {
                failure.execution_state = result.get("tool_failure")
                    .and_then(|value| serde_json::from_value::<ToolFailure>(value.clone()).ok())
                    .map(|failure| failure.execution_state)
                    .unwrap_or(codex_protocol::tool_failure::ToolExecutionState::Completed);
            }
            failure.effects = match recovery["effects_state"].as_str() {
                Some("none") => ToolEffectsState::None,
                Some("reported") => ToolEffectsState::Reported,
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
            essential_inline: serde_json::json!({ "state": "aborted", "tool_failure": self.failure() }),
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "outcome": "recoverable_cancellation",
            "tool_failure": self.failure(),
        }))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        match payload {
            ToolPayload::ToolSearch { .. } => ResponseInputItem::ToolSearchOutput {
                call_id: call_id.to_string(),
                status: "aborted".to_string(),
                execution: "client".to_string(),
                tools: Vec::new(),
                omitted_result_count: None,
            },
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
            _ => serde_json::json!({ "status": "aborted", "message": self.message, "tool_failure": self.failure() }),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecShutdownStatus {
    CancellationRequested,
    ShutdownConfirmed,
    ShutdownUncertain,
}

#[derive(Debug, Clone, Copy, serde::Deserialize, Serialize)]
pub(crate) enum ExecOutputEncoding {
    #[serde(rename = "windows-1252")]
    Windows1252,
    #[serde(rename = "utf-16le")]
    Utf16Le,
}

impl ExecOutputEncoding {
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
pub(crate) use mixed_search::BoundSearch;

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
        // The owner confirmed the cancellation it was asked for, tree cleanup included,
        // so the nonzero exit is that request's expected result rather than a failure.
        let cancellation_confirmed = self.process_exited
            && self.process_id.is_none()
            && self.session_capabilities.as_ref().and_then(|capabilities| capabilities.shutdown)
                == Some(ExecShutdownStatus::ShutdownConfirmed);
        if self.sandbox_denied
            || self.error.is_some()
            || (self.process_exited
                && self.exit_code != Some(0)
                && !self.search_no_match_is_success()
                && !self.comparison_completed()
                && !cancellation_confirmed)
        {
            ToolOutputOutcome::Failure
        } else if self.process_id.is_some() {
            ToolOutputOutcome::Yielded
        } else if self.exit_code == Some(0)
            || self.search_no_match_is_success()
            || self.comparison_completed()
            || cancellation_confirmed
        {
            ToolOutputOutcome::Success
        } else {
            ToolOutputOutcome::Failure
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        let outcome = self.outcome_for_logging();
        // Successful observations may be source text, diffs, or external data.
        // Diagnostic normalization must not erase their whitespace, values, or metadata.
        let mut signal = match outcome {
            ToolOutputOutcome::Success => Some(serde_json::json!({
                "kind": "semantic_evidence",
                "semantic_evidence": successful_command_evidence(&self.raw_output, self.hook_command.as_deref()),
            })),
            ToolOutputOutcome::Failure => {
                let semantic_evidence = failed_command_evidence(&self.raw_output, self.hook_command.as_deref());
                Some(serde_json::json!({
                    "kind": "semantic_evidence",
                    "outcome": "failure",
                    "failure_signature": command_failure_signature(&semantic_evidence, self.exit_code),
                    "semantic_evidence": semantic_evidence,
                }))
            }
            ToolOutputOutcome::Yielded => Some(serde_json::json!({})),
            ToolOutputOutcome::TimedOut | ToolOutputOutcome::Skipped => None,
        }?;
        signal["process_observation_progress"] =
            serde_json::json!(!self.raw_output.is_empty() || self.process_exited);
        signal["empty_output"] = serde_json::json!(self.raw_output.is_empty());
        signal["command_evidence"] = serde_json::json!(true);
        let shutdown_confirmed = self.session_capabilities.as_ref()
            .and_then(|capabilities| capabilities.shutdown)
            == Some(ExecShutdownStatus::ShutdownConfirmed);
        if self.process_exited
            && self.process_id.is_none()
            && (self.exit_code.is_some()
                || self.error.is_some()
                || self.sandbox_denied
                || shutdown_confirmed)
        {
            // Successful termination acknowledges cancellation, not validation.
            signal["collected_command_passed"] = serde_json::json!(
                self.exit_code == Some(0)
                    && self.error.is_none()
                    && !self.sandbox_denied
                    && !shutdown_confirmed
            );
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
            function_tool_response(
                call_id,
                payload,
                vec![FunctionCallOutputContentItem::InputText {
                    text: self.response_text_from_raw(raw_output.as_ref()),
                }],
                Some(self.success_for_logging()),
            ),
            Some(self.projection_metadata_from_raw(raw_output.as_ref())),
        )
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let raw_output = String::from_utf8_lossy(&self.raw_output);
        function_tool_response(
            call_id,
            payload,
            vec![FunctionCallOutputContentItem::InputText {
                text: self.response_text_from_raw(raw_output.as_ref()),
            }],
            Some(self.success_for_logging()),
        )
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
        struct UnifiedExecCodeModeResult {
            #[serde(skip_serializing_if = "Option::is_none")]
            validation_receipt_id: Option<String>,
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
            execution_state: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_id: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_capabilities: Option<ExecSessionCapabilities>,
            process_exited: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_drained: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            search_no_match: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            outcome: Option<&'static str>,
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
            raw_output_artifact_retention_limit_reason: Option<&'static str>,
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
            recovery_scope: Option<&'static str>,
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
        let raw_output_artifact_retention_limit_hit = self
            .raw_output_artifact
            .as_ref()
            .is_some_and(RawOutputArtifact::retention_limit_hit);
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
        let result = UnifiedExecCodeModeResult {
            validation_receipt_id: self.validation_receipt_id.clone(),
            criterion_evidence: self.criterion_evidence.clone(),
            output_reference: RawOutputArtifact::output_reference(self.raw_output_artifact.as_ref()),
            environment_receipt: self.environment_receipt.clone(),
            tool_failure: self.tool_failure(),
            quiet_success: self.quiet_success_applied().then_some(true),
            // Report the owner's outcome for ordinary and quiet commands alike.
            // A live handle, unknown exit or shutdown is not a completed check.
            success: if self.sandbox_denied {
                Some(false)
            } else if self.process_exited
                && self.process_id.is_none()
                && self.output_drained() == Some(true)
                && self.session_capabilities.and_then(|caps| caps.shutdown).is_none()
                && (self.exit_code.is_some() || self.error.is_some())
            {
                Some(self.success_for_logging())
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
                    && !raw_output_artifact_retention_limit_hit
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
            process_exited: self.process_exited,
            output_drained: self.output_drained(),
            search_no_match: self.search_no_match_is_success().then_some(true),
            outcome: self.result_outcome(),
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
            raw_output_artifact_retention_limit_hit,
            raw_output_artifact_retention_limit_reason: self
                .raw_output_artifact
                .as_ref()
                .and_then(RawOutputArtifact::retention_limit_reason),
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

pub(crate) fn semantic_evidence_sampling_signal(semantic_evidence: JsonValue) -> JsonValue {
    serde_json::json!({
        "kind": "semantic_evidence",
        "semantic_evidence": semantic_evidence,
    })
}

pub(crate) fn semantic_failure_sampling_signal(semantic_evidence: JsonValue) -> JsonValue {
    let failure_signature = format!(
        "tool-output-v1:{}",
        crate::tool_history::sha256(
            serde_json::to_vec(&semantic_evidence)
                .unwrap_or_default()
                .as_slice(),
        )
    );
    serde_json::json!({
        "kind": "semantic_evidence",
        "outcome": "failure",
        "failure_signature": failure_signature,
        "semantic_evidence": semantic_evidence,
    })
}

fn canonical_output_evidence(raw_output: &[u8]) -> Vec<String> {
    vec![format!(
        "canonical-output-v1:{}",
        crate::tool_history::sha256(raw_output)
    )]
}

pub(crate) fn declared_lineage_evidence(raw_output: &[u8]) -> Option<JsonValue> {
    declared_lineage_evidence_with_integrity(raw_output, false)
}

pub(crate) fn declared_file_lineage_evidence(raw_output: &[u8]) -> Option<JsonValue> {
    declared_lineage_evidence_with_integrity(raw_output, true)
}

fn declared_lineage_evidence_with_integrity(
    raw_output: &[u8],
    require_content_hash: bool,
) -> Option<JsonValue> {
    // Self-declared attribution is descriptive only. Even a valid checksum
    // establishes document consistency, not a trusted producer relationship.
    // Consumers must retain native content identity for novelty/convergence.
    const KEY: &[u8] = b"\"evidence_lineage\"";
    if !raw_output.windows(KEY.len()).any(|window| window == KEY) {
        return None;
    }
    let mut body = None;
    let mut value: JsonValue = serde_json::from_slice(raw_output).ok().or_else(|| {
        // Human-readable reports carry one explicit header, not arbitrary JSON
        // found in quoted source or examples elsewhere in the document.
        let (header, contents) = std::str::from_utf8(raw_output).ok()?.split_once('\n')?;
        body = Some(contents.as_bytes());
        let header = header.strip_suffix('\r').unwrap_or(header);
        serde_json::from_str(
            header
                .strip_prefix("<!-- codex-evidence: ")?
                .strip_suffix(" -->")?,
        )
        .ok()
    })?;
    let lineage = value.as_object_mut()?.remove("evidence_lineage")?;
    if require_content_hash || lineage.get("content_sha256").is_some() {
        let expected = lineage.get("content_sha256")?.as_str()?;
        let actual = match body {
            Some(body) => crate::tool_history::sha256(body),
            None => {
                // File producers use compact UTF-8 JSON with recursively
                // sorted keys, excluding the top-level lineage metadata.
                value.sort_all_objects();
                crate::tool_history::sha256(&serde_json::to_vec(&value).ok()?)
            }
        };
        if expected != actual {
            return None;
        }
    }
    let source = lineage.get("source")?.as_str().filter(|source| {
        !source.is_empty() && !matches!(*source, "read_file" | "artifact" | "workspace-command")
    })?;
    let identity = lineage
        .get("identity")
        .filter(|identity| !identity.is_null())?;
    Some(serde_json::json!({
        "source": source,
        "scope": lineage.get("scope").cloned().unwrap_or(JsonValue::Null),
        "identity": identity,
    }))
}

pub(crate) fn successful_command_evidence(raw_output: &[u8], command: Option<&str>) -> Vec<String> {
    // The executor owns the command string (also retained for live-process
    // polls). Only a recognized validation producer may normalize diagnostic
    // framing on success; ordinary reads still identify the exact source bytes.
    if command.is_some_and(|command| {
        matches!(
            crate::validation::classify_validation_script(command),
            crate::validation::ValidationClassification::Validation { .. }
        )
    }) {
        validation_diagnostic_evidence(raw_output)
    } else {
        canonical_output_evidence(raw_output)
    }
}

pub(crate) fn failed_command_evidence(raw_output: &[u8], command: Option<&str>) -> Vec<String> {
    if command.is_some_and(|command| matches!(
        crate::validation::classify_validation_script(command),
        crate::validation::ValidationClassification::Validation { leaves, .. }
            if leaves.iter().any(|leaf| leaf.operation == crate::validation::ValidationOperation::Test)
    )) {
        return test_failure_evidence(raw_output)
            .unwrap_or_else(|| canonical_output_evidence(raw_output));
    }
    // Unrecognized producers have no diagnostic-framing contract. Even for
    // recognized validators, preserve the diagnostic owner and whitespace;
    // normalize only well-known volatile framing, never generic prose facts.
    if command.is_some_and(|command| {
        matches!(
            crate::validation::classify_validation_script(command),
            crate::validation::ValidationClassification::Validation { .. }
        )
    }) {
        return validation_diagnostic_evidence(raw_output);
    }
    canonical_output_evidence(raw_output)
}

// Validation success does not make diagnostic owners or source whitespace
// disposable. Share the failure path's conservative framing normalization.
fn validation_diagnostic_evidence(raw_output: &[u8]) -> Vec<String> {
    match std::str::from_utf8(raw_output) {
        Ok(text) => canonical_output_evidence(normalize_tool_failure_text(text).as_bytes()),
        Err(_) => canonical_output_evidence(raw_output),
    }
}

fn test_failure_evidence(raw_output: &[u8]) -> Option<Vec<String>> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static FAILED_TEST: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"^(?:FAIL\s+\[\s*[^]]+\]\s+(?:\(\s*\d+/\d+\)\s+)?(?P<nextest>.+)",
            r"|test (?P<rust>.+) \.\.\. FAILED",
            r"|FAILED (?P<pytest>\S+)(?: - (?P<message>.*))?)$"
        ))
        .expect("valid failed test regex")
    });
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static RUNNER_INDEX: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r"\(\s*\d+/\d+\)\s*").expect("valid runner index regex")
    });
    let output = strip_ansi_sequences(std::str::from_utf8(raw_output).ok()?);
    let mut names = std::collections::BTreeSet::new();
    let mut diagnostics = Vec::<(String, Vec<String>)>::new();
    // Terminal statuses and summaries are evidence, not disposable framing.
    let mut statuses = Vec::new();
    let mut current = None;
    let mut section = String::new();
    for line in output.lines() {
        if let Some(captures) = FAILED_TEST.captures(line.trim()) {
            let name = captures
                .name("nextest")
                .or_else(|| captures.name("rust"))
                .or_else(|| captures.name("pytest"))?;
            names.insert(name.as_str().to_string());
            if let Some(message) = captures.name("message") {
                diagnostics.push((
                    name.as_str().to_string(),
                    vec![message.as_str().to_string()],
                ));
            }
            current = None;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("---") || trimmed.starts_with("___") {
            // nextest/libtest/pytest delimit diagnostic blocks. Retain the
            // owning test/binary rather than mixing messages across tests.
            section = RUNNER_INDEX
                .replace_all(trimmed.trim_matches(['-', '_', ' ']), "")
                .into_owned();
            current = None;
        } else if trimmed.starts_with("thread '") && trimmed.contains(" panicked at ") {
            let normalized = normalize_test_diagnostic_line(line);
            let (owner, location) = normalized.split_once(" panicked at ")?;
            diagnostics.push((format!("{section}\n{owner}"), vec![location.to_string()]));
            current = Some(diagnostics.len() - 1);
        } else if trimmed.starts_with("test result:")
            || trimmed.starts_with("Summary ")
            || ["PASS ", "SKIP ", "TIMEOUT ", "test "]
                .iter()
                .any(|prefix| trimmed.starts_with(prefix))
        {
            statuses.push(
                RUNNER_INDEX
                    .replace_all(&normalize_test_diagnostic_line(line), "")
                    .into_owned(),
            );
            current = None;
        } else {
            if let Some(index) = current {
                // Keep the whole assertion, including left/right values and
                // whitespace and identifiers. Only block order is insignificant.
                diagnostics[index].1.push(line.to_string());
            } else if trimmed.starts_with("E ") {
                diagnostics.push((section.clone(), vec![line.to_string()]));
            } else if trimmed.starts_with("run id: ") {
                // This is runner framing only outside a diagnostic block.
            } else if !trimmed.is_empty() {
                // An unaccounted line may contain another diagnostic. Do not
                // replace exact evidence with an incomplete parsed identity.
                return None;
            }
        }
    }
    if names.is_empty() || diagnostics.is_empty() {
        return None;
    }
    diagnostics.sort();
    statuses.sort();
    Some(vec![format!(
        "test-failures-v3:{}",
        crate::tool_history::sha256(
            serde_json::to_vec(&(names, diagnostics, statuses))
                .ok()?
                .as_slice()
        )
    )])
}

fn normalize_test_diagnostic_line(line: &str) -> String {
    if ["left:", "right:", "expected:", "actual:"]
        .iter()
        .any(|prefix| line.trim_start().starts_with(prefix))
    {
        return line.to_string();
    }
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static VOLATILE: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"(?P<duration>^\s*(?:FAIL|PASS|SKIP|TIMEOUT)\s+\[)\s*\d+(?:\.\d+)?s\]",
            r"|(?P<thread>^thread '[^']*') \(\d+\)"
        ))
        .expect("valid test diagnostic regex")
    });
    VOLATILE
        .replace_all(
            &normalize_command_diagnostic_line(line),
            "${duration}${thread}<volatile>",
        )
        .into_owned()
}

fn command_failure_signature(semantic_evidence: &[String], exit_code: Option<i32>) -> String {
    format!(
        "command-failure-v1:{}",
        crate::tool_history::sha256(
            format!("exit_code={exit_code:?}\n{}", semantic_evidence.join("\n")).as_bytes()
        )
    )
}

/// Normalize only recognizable producer framing. Durations in source, diffs,
/// application data, or assertion messages remain substantive evidence.
fn normalize_command_diagnostic_line(line: &str) -> String {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static RUNNER_DURATION: std::sync::LazyLock<regex_lite::Regex> =
        std::sync::LazyLock::new(|| {
            regex_lite::Regex::new(concat!(
                r"^(?P<prefix>\s*(?:",
                r"test result: (?:ok|FAILED)\. .+; finished in ",
                r"|Finished (?:test|(?:`[^`]+`|\w+) profile.*) in ",
                r"|(?:=+\s*)?\d+ (?:passed|failed|skipped|error|errors|xfailed|xpassed)",
                r"(?:, \d+ (?:passed|failed|skipped|error|errors|xfailed|xpassed))* in ",
                r"|Summary \[\s*)",
                r")(?P<duration>\d+(?:\.\d+)?(?:ms|s| seconds?))",
                r"(?P<suffix>\s*(?:=+)?|\].*)$"
            ))
            .expect("valid runner duration regex")
        });
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static LOG_TIMESTAMP: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"^(?P<prefix>\s*)",
            r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?",
            r"(?P<suffix>\s+(?:TRACE|DEBUG|INFO|WARN|ERROR|trace|debug|info|warn|error)\b.*)$"
        ))
        .expect("valid diagnostic log prefix regex")
    });
    let trimmed = line.trim_start();
    let runner = trimmed.starts_with("test result: ")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Summary [")
        || trimmed.starts_with('=')
        || trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let timestamp = trimmed.as_bytes().get(4) == Some(&b'-')
        && trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let line = if runner {
        RUNNER_DURATION.replace(line, "${prefix}<time>${suffix}")
    } else {
        std::borrow::Cow::Borrowed(line)
    };
    if timestamp {
        LOG_TIMESTAMP
            .replace(&line, "${prefix}<time>${suffix}")
            .into_owned()
    } else {
        line.into_owned()
    }
}

/// Stop-hook claims may contain measurements, deadlines and timestamps. Only
/// recognizable diagnostic framing is volatile, not arbitrary temporal values.
pub(crate) fn normalize_observation_text(text: &str) -> String {
    normalize_tool_failure_text(text)
}

pub(crate) fn normalize_tool_failure_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = line
            .strip_suffix('\n')
            .map_or((line, ""), |body| (body, "\n"));
        let body = normalize_command_diagnostic_line(body);
        // Preserve diagnostic ownership, replacing only numeric coordinates.
        // A linear scan avoids the greedy multiline regex's backtracking on
        // long source/log lines, and never collapses ordinary numeric facts.
        // Compiler locations are carried by an arrow-prefixed field. A
        // path-looking substring in an assertion or application value is data.
        let location_field = body.trim_start().strip_prefix("--> ")
            .or_else(|| body.trim_start().strip_prefix("::: "));
        let location = location_field.and_then(|field| {
            let base = body.len() - field.len();
            field.rmatch_indices(':').find_map(|(at, _)| {
            let start = base + at;
            let owner = &body[..start];
            if field[..at].contains(['"', '\'']) { return None; }
            if ![
                ".rs", ".py", ".js", ".ts", ".tsx", ".jsx", ".c", ".cpp", ".h", ".java",
            ]
            .iter()
            .any(|extension| owner.ends_with(extension))
            {
                return None;
            }
            let bytes = body.as_bytes();
            let mut end = start + 1;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == start + 1 {
                return None;
            }
            if bytes.get(end) == Some(&b':') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
                end += 1;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
            }
            body[end..].trim().is_empty().then_some(start..end)
            })
        });
        if let Some(location) = location {
            normalized.push_str(&body[..location.start]);
            normalized.push_str(":<location>");
            normalized.push_str(&body[location.end..]);
        } else {
            normalized.push_str(&body);
        }
        normalized.push_str(newline);
    }
    normalized
}

fn strip_ansi_sequences(line: &str) -> String {
    let mut stripped = String::with_capacity(line.len());
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            stripped.push(character);
            continue;
        }
        if characters.peek() != Some(&'[') {
            continue;
        }
        characters.next();
        for character in characters.by_ref() {
            if ('@'..='~').contains(&character) {
                break;
            }
        }
    }
    stripped
}

pub(crate) fn declared_validation_metadata(
    validation: &codex_protocol::validation::ValidationCommandContext,
) -> JsonValue {
    serde_json::json!({
        "covered_paths": validation.covered_paths,
        "coverage_status": "unverified",
    })
}

pub(crate) fn attach_command_validation(
    signal: &mut JsonValue,
    raw_output: &[u8],
    validation: Option<&crate::validation::CommandValidation>,
    exit_code: Option<i32>,
    terminal: bool,
) {
    let Some(validation) = validation else { return };
    signal["command_validation"] = validation.signal();
    signal["command_validation"]["compile"] = serde_json::json!(validation.execution_context.as_ref()
        .and_then(|context| context.command.split_first())
        .is_some_and(|(program, args)| {
            crate::validation::classify_validation_policy(
                &crate::tools::handlers::command_shape::CommandInvocation::Argv {
                    program: program.clone(), args: args.to_vec(),
                },
            ) == crate::validation::ValidationPolicyClassification::TargetedCompilation
        }));
    if !terminal || !validation.is_validation() {
        return;
    }
    let failed = exit_code != Some(0);
    let evidence = if failed {
        validation
            .is_test()
            .then(|| test_failure_evidence(raw_output))
            .flatten()
            .unwrap_or_else(|| validation_diagnostic_evidence(raw_output))
    } else {
        validation_diagnostic_evidence(raw_output)
    };
    signal["semantic_evidence"] = serde_json::json!(evidence);
    if failed {
        signal["failure_signature"] =
            serde_json::json!(command_failure_signature(&evidence, exit_code));
    } else {
        if let Some(lineage) = declared_lineage_evidence(raw_output) {
            signal["declared_lineage"] = lineage;
        }
    }
}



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
        self.stream_ranges = None;
        self.stream_chunks = None;
        self.original_token_count = Some(0);
    }

    fn quiet_success_candidate(&self) -> bool {
        self.quiet_on_success
            && !self.sandbox_denied
            && self.process_exited
            && self.process_id.is_none()
            && self.exit_code == Some(0)
            && self.error.is_none()
            && self.process_output.as_ref().is_some_and(|snapshot| {
                snapshot.output_closed
            })
    }

    fn quiet_success_applied(&self) -> bool {
        self.quiet_success_candidate()
            && self
                .raw_output_artifact
                .as_ref()
                .is_some_and(|artifact| {
                    artifact.capture_finalized_complete()
                        && (artifact.is_plain_command_log()
                            || self.process_output.as_ref().is_some_and(|snapshot| {
                                snapshot.streams_are_exact
                                    && snapshot.aggregated_output_is_exact
                                    && artifact.retained_bytes()
                                        == Some(snapshot.aggregated_output.len() as u64)
                            }))
                })
    }

    fn missing_output_selectors(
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

    fn recovery_scope(&self, selectors: &[JsonValue]) -> Option<&'static str> {
        let artifact = self.raw_output_artifact.as_ref()?;
        let [selector] = selectors else { return None; };
        if selector["kind"] == "bytes"
            && selector["start"].as_u64() == Some(0)
            && selector["end"].as_u64() == artifact.retained_bytes()
        {
            return Some(if artifact.is_plain_command_log() {
                "retained_command_log"
            } else {
                "retained_artifact_may_overlap_display"
            });
        }
        if !artifact.is_plain_command_log()
            && self.output_ranges.as_ref().is_some_and(|ranges| ranges.gap.is_some())
            && selector["kind"] == "bytes"
        {
            return Some("collector_scope_may_overlap_display");
        }
        None
    }

    fn missing_output_selector(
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
        if self.raw_output_artifact.as_ref().is_some_and(RawOutputArtifact::is_plain_command_log) {
            // Equal lengths do not prove equal order after per-stream UTF-8
            // aggregation. Whole-log line numbers require the collector's map.
            if retained == self.raw_output.len() as u64
                && self.output_ranges.as_ref().is_some_and(|ranges| {
                    ranges.range == (0..retained) && ranges.gap.is_none()
                })
                && std::str::from_utf8(&self.raw_output).is_ok()
                && let Some((start, end)) = omitted_lines
            {
                return Some(serde_json::json!({"kind":"lines","start":start,"end":end}));
            }
            // Poll byte offsets do not establish whole-log line numbers.
            // A first-page hint cannot recover an omitted middle or suffix.
            // Name the full retained log instead; the reader owns bounded
            // pages and continuation, and recovery_scope labels the overlap.
            // The projection normalizes CRLF; that alone omits nothing.
            let differs = if raw_output.contains("\r\n") {
                raw_output.replace("\r\n", "\n") != output
            } else {
                raw_output != output
            };
            return (retained > 0
                && (differs
                    || std::str::from_utf8(&self.raw_output).is_err()
                    || retained > self.raw_output.len() as u64
                    || self.output_ranges.as_ref().is_some_and(|r| r.gap.is_some())))
                .then(|| serde_json::json!({"kind":"bytes","start":0,"end":retained}));
        }
        if self.raw_output.is_empty() {
            return None;
        }
        // A live capture's length lags the producer's coalesced bytes, which
        // finish appends before any reader can open it. Clip only to what the
        // capture can still retain, not to what it has received so far.
        let bound = self
            .raw_output_artifact
            .as_ref()
            .and_then(RawOutputArtifact::recovery_selector_bound)
            .map_or(retained, |bound| bound.max(retained));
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
            if std::str::from_utf8(&self.raw_output).is_err() {
                return bytes_selector(ranges.range.start, ranges.range.end);
            }
            let (start_line, end_line) = omitted_lines?;
            if ranges.range.start == 0 && ranges.range.end == retained {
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
        if (self.quiet_success_candidate() || failed_terminal)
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
        if self.raw_output.is_empty()
            || self
                .output_ranges
                .as_ref()
                .is_some_and(|ranges| ranges.gap.is_some())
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

    fn result_outcome(&self) -> Option<&'static str> {
        if self.sandbox_denied || self.error.is_some() || !self.process_exited || self.process_id.is_some()
            || self.session_capabilities.is_some_and(|caps| caps.shutdown.is_some()) { return None; }
        self.search_scope.as_ref()?.outcome(self.exit_code, self.process_output.as_deref()?)
    }

    fn comparison_completed(&self) -> bool {
        self.exit_code == Some(1) && self.result_outcome() == Some("differences_found")
    }

    pub(crate) fn search_no_match_is_success(&self) -> bool {
        (self.exit_code == Some(1) && self.result_outcome() == Some("no_match")) ||
        Self::classified_search_no_match_is_success(
            self.search_no_match && !self.sandbox_denied,
            self.exit_code,
            self.error.as_deref(),
            self.process_exited,
            self.process_id.is_none(),
            self.process_output.as_deref(),
        )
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

    fn execution_state(&self) -> &'static str {
        if self.process_exited {
            "exited"
        } else if self.process_id.is_some() {
            "running"
        } else {
            "unknown"
        }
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

    fn projection_metadata_from_raw(&self, raw_output: &str) -> ToolOutputProjectionMetadata {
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

    fn model_output_max_tokens(&self) -> usize {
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

    fn projected_model_output(
        &self,
        raw_output: &str,
        hard_limit_cap: Option<usize>,
    ) -> ProjectedModelOutput {
        self.projected_model_output_at_limit(
            raw_output,
            self.model_output_limits(raw_output, hard_limit_cap),
        )
    }

    fn projected_model_output_at_limit(
        &self,
        raw_output: &str,
        limits: OutputLimitResolution,
    ) -> ProjectedModelOutput {
        if self.quiet_success_applied() {
            return ProjectedModelOutput {
                displayed_source_bytes: Some(0),
                represented_producer_bytes: Some(0),
                text: QUIET_SUCCESS_SUMMARY.to_string(),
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
        let (truncated, omitted_lines, spans, has_line_markers) = match summarized.as_ref() {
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
            projected_text = format!(
                "[line numbers below are relative to this output chunk, which starts at byte {start} of the retained artifact; use the recovery recipe or byte selectors]\n{projected_text}"
            );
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
                || self
                    .output_ranges
                    .as_ref()
                    .is_some_and(|ranges| ranges.gap.is_some())
                || (self.output_ranges.is_none()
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
    fn retained_terminal_output(&self, token_limit: usize) -> Option<&str> {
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

    fn response_text_from_raw(&self, raw_output: &str) -> String {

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
    crate::tools::handlers::validation_diagnostic_range(
        "validation:diagnostics",
        raw_output.as_bytes(),
    )
    .into_iter()
    .collect()
}

pub(crate) const QUIET_SUCCESS_SUMMARY: &str =
    "Command completed successfully (exit code 0); output retained for recovery.";

struct ProjectedModelOutput {
    displayed_source_bytes: Option<usize>,
    represented_producer_bytes: Option<usize>,
    text: String,
    reduced: bool,
    /// Producer-owned, chunk-relative recovery ranges. A ranked summary
    /// can name a diagnostic group instead of an arbitrary unselected run.
    omitted_lines: Vec<(usize, usize)>,
}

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

