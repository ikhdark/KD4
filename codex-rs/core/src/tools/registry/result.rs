use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::PendingOwnerDrainedContinuation;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use codex_turn_timing::NativeOperationKind;
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;
use std::sync::Arc;
use std::time::Instant;

use super::AnyToolResult;
use super::feedback::with_model_delivery_notice;
use super::feedback::with_operation_history_notice;
use super::ModelToolProjection;
use super::output_projection::consolidated_history_output_text;
use super::output_projection::history_output_text;
use super::output_projection::prepare_model_projection;
use super::output_projection::preserved_non_text_content;
use super::output_projection::project_model_output;
use super::output_projection::valid_owner_drained_receipt;
use super::precomputed_projection_source_dependencies;
use super::projection_is_provider_visible;
use super::record_lifecycle_phase;

/// The response and artifact still settle normally. Only a matching immutable
/// provider input may replace this exact body with the recovery-only view.
#[derive(Debug)]
pub(crate) struct ProviderReadOffer {
    pub(crate) call_id: String,
    pub(crate) execution_id: String,
    pub(crate) full: String,
    pub(crate) offer: String,
    pub(crate) receipt: Value,
    pub(crate) history: Option<Value>,
}

fn exact_read_offer(output: &ResponseInputItem, receipt: &Value) -> Option<(String, String)> {
    let ResponseInputItem::FunctionCallOutput { output, .. } = output else {
        return None;
    };
    let FunctionCallOutputBody::Text(full) = &output.body else {
        return None;
    };
    let mut packet: Value = serde_json::from_str(full).ok()?;
    let artifact_id = packet["artifact_id"].as_str()?;
    let bytes = packet["canonical_bytes"].as_u64()?;
    if output.success != Some(true)
        || packet["complete"] != true
        || packet["retained_artifact_complete"] != true
        || packet["retained_bytes"] != bytes
        || packet["source_sha256"] != receipt["contentSha256"]
        || receipt["contentBytes"] != bytes
        || ["recovery", "continuation", "delivery_note", "selector_errors",
            "selector_bindings", "inspection_proof_error", "snapshot_error"]
            .iter().any(|key| packet.get(*key).is_some())
    {
        return None;
    }
    let rows = packet["results"].as_array()?;
    if rows.is_empty() || rows.iter().any(|row| {
        row["selector"]["kind"] != "bytes" || !codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row)
        || !row["text"].is_string()
        || row.as_object().is_none_or(|row| row.keys().any(|key| !matches!(
            key.as_str(), "selector" | "status" | "complete" | "canonical_range" | "text" | "selector_index"
        )))
    }) {
        return None;
    }
    let selectors = receipt["ranges"].as_array()?.iter().map(|range| {
        let start = range[0].as_u64()?;
        let end = range[1].as_u64()?;
        (start < end && end <= bytes).then(|| serde_json::json!({"kind":"bytes", "start":start, "end":end}))
    }).collect::<Option<Vec<_>>>()?;
    if selectors.is_empty() || selectors.len() > 64 {
        return None;
    }
    let recovery = serde_json::json!({
        "tool":"read_tool_output",
        "arguments":{"artifact_id":artifact_id, "selectors":selectors},
        "selection_complete":false, "file_complete":false,
    });
    packet["complete"] = Value::Bool(false);
    packet["file_complete"] = Value::Bool(false);
    packet["delivered_selection_complete"] = Value::Bool(false);
    packet["selection_status"] = serde_json::json!(codex_tool_artifacts::SelectionStatus::Partial);
    packet["results"] = serde_json::json!([]);
    packet.as_object_mut()?.remove("readback_sha256");
    packet["recovery"] = recovery;
    packet["delivery_note"] = serde_json::json!(
        "The read succeeded, but this request carried no source bytes from it. Use recovery.arguments with read_tool_output for the exact retained ranges."
    );
    let offer = packet.to_string();
    (offer.len() < full.len()).then(|| (full.clone(), offer))
}

pub(crate) fn record_tool_result_measurement(
    turn: &TurnContext,
    execution_id: &str,
    call_id: &str,
    native_name: Option<&str>,
    owner_history: Option<&Value>,
    result: &Result<AnyToolResult, FunctionCallError>,
) {
    use sha2::Digest;
    let timing = &turn.turn_timing_state;
    let native_kind = match native_name {
        Some("read_file" | "read_tool_output") => Some(NativeOperationKind::Read),
        Some("exec_command") => Some(NativeOperationKind::Command),
        _ => None,
    };
    if let Some(kind) = native_kind {
        let signal = result.as_ref().ok().and_then(|result| result.result.sampling_request_signal());
        // Success often has no model-facing advisory. Use owner settlement;
        // a synthetic cancellation can instead carry its own current history.
        let history = owner_history.or_else(|| {
            result.as_ref().ok()?.operation_history.as_ref().filter(|history| {
                history.pointer("/instance/call_id").and_then(Value::as_str) == Some(call_id)
            })
        }).cloned();
        let receipt = signal.as_ref().and_then(|signal| signal.get("native_read"));
        let staged = native_name == Some("read_file")
            && turn.extension_data.get::<crate::session::turn::ProviderReadOffers>()
                .zip(result.as_ref().ok())
                .zip(receipt)
                .is_some_and(|((offers, result), receipt)| {
                    result.provider_read_offer_eligible && !result.workspace_source_invalidated
                        && exact_read_offer(&result.response(), receipt).is_some_and(|(full, offer)| {
                            let digest = sha2::Sha256::digest(full.as_bytes()).into();
                            let staged = offers.stage(ProviderReadOffer {
                                call_id: call_id.to_owned(), execution_id: execution_id.to_owned(),
                                full, offer, receipt: receipt.clone(), history: history.clone(),
                            });
                            if staged {
                                turn.extension_data
                                    .get_or_init(crate::session::turn::terminal_read_delivery::TerminalReadDelivery::default)
                                    .remember_exact(call_id, digest);
                            }
                            staged
                        })
                });
        if native_name == Some("read_file")
            && let Ok(result) = result
            && result.provider_read_offer_eligible
            && !result.workspace_source_invalidated
            && signal.as_ref().is_some_and(|signal| signal["provider_terminal_read_eligible"] == true)
        {
            turn.extension_data
                .get_or_init(crate::session::turn::terminal_read_delivery::TerminalReadDelivery::default)
                .stage(&result.response());
        }
        if !staged {
            timing.record_native_operation(execution_id, call_id, kind.as_str(), receipt.cloned(), history);
        }
    }
    #[derive(Default)]
    struct OutputMeasurement {
        bytes: u64,
        hasher: Sha256,
    }
    impl std::io::Write for OutputMeasurement {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes += bytes.len() as u64;
            self.hasher.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut rendered = OutputMeasurement::default();
    // The rendered envelope contains a unique call ID. Keep that integrity hash
    // and also fingerprint the output alone for cross-call comparisons.
    let mut body = None;
    let (serialized, projection) = match result {
        Ok(result) => {
            let response = result.response();
            let mut digest = OutputMeasurement::default();
            let written = match &response {
                ResponseInputItem::FunctionCallOutput { output, .. }
                | ResponseInputItem::CustomToolCallOutput { output, .. } => {
                    serde_json::to_writer(&mut digest, &output.body).is_ok()
                }
                ResponseInputItem::McpToolCallOutput { output, .. } => {
                    serde_json::to_writer(&mut digest, output).is_ok()
                }
                _ => false,
            };
            if written {
                body = Some((hex::encode(digest.hasher.finalize()), digest.bytes));
            }
            (serde_json::to_writer(&mut rendered, &response), result.model_projection.as_ref())
        }
        Err(error) => (serde_json::to_writer(&mut rendered, &serde_json::json!({"error":error.to_string()})), None),
    };
    if serialized.is_err() {
        timing.record_tool_output_measurement(call_id, execution_id, serde_json::Value::Null);
        return;
    }
    let rendered_hash = hex::encode(rendered.hasher.finalize());
    let (canonical_hash, original_bytes, truncated) = projection.map_or_else(
        || (rendered_hash.clone(), rendered.bytes, false),
        |projection| (projection.canonical_sha256.clone(), projection.canonical_bytes,
            projection.projection_truncated || projection.omitted_sections > 0),
    );
    // Preserve typed attribution independently of script/outer display, without
    // copying diagnostics, operation handles or arbitrary failure details.
    let failure = match result {
        Ok(result) => result.result.tool_failure(),
        Err(error) => Some(error.failure()),
    };
    let failure = failure.map(|failure| {
        let mut facts = serde_json::json!({
            "code": failure.code,
            "execution_state": failure.execution_state,
            "effects": failure.effects,
            "retry_safe": failure.retry_safe,
        });
        if failure.code == codex_protocol::tool_failure::ToolFailureCode::PermissionDenied
            && let Some(denial) = failure.details.as_ref().and_then(|details| details.get("permission_denial"))
            && let (Some(source), Some(scope)) = (denial["source"].as_str(), denial["scope"].as_str())
            && source.len() <= 64 && scope.len() <= 64
        {
            facts["permission_denial"] = serde_json::json!({"source": source, "scope": scope});
        }
        if let Some(kind) = failure.details.as_ref()
            .and_then(|details| details.get("unavailable"))
            .filter(|tag| tag.is_string())
            .and_then(|tag| super::ToolUnavailableReason::deserialize(tag).ok())
        {
            facts["unavailable"] = serde_json::json!(kind);
        }
        facts
    });
    let mut measurement = serde_json::json!({
        "byteAccounting":"canonical_and_rendered_v1",
        "contentSha256":canonical_hash, "originalBytes":original_bytes,
        "renderedSha256":rendered_hash, "renderedBytes":rendered.bytes,
        "truncated":truncated,
        "toolFailure":failure,
    });
    if let Some((hash, bytes)) = body {
        measurement["outputBodySha256"] = hash.into();
        measurement["outputBodyJsonBytes"] = bytes.into();
    }
    if native_name == Some("apply_patch")
        && let Ok(result) = result
        && let Some(patch) = result.result.patch_measurement()
    {
        measurement["patch"] = patch;
    }
    timing.record_tool_output_measurement(call_id, execution_id, measurement);
}

impl ModelToolProjection {
    pub(super) async fn record_facts(&self, invocation: &ToolInvocation, provider_visible: bool) {
        invocation
            .step_context
            .turn
            .turn_timing_state
            .record_tool_output_projection_facts_async(
                self.canonical_bytes,
                self.canonical_tokens,
                self.model_bytes,
                self.projected_tokens,
                self.artifact_created,
                self.artifact_reused,
                self.projection_truncated,
                self.omitted_sections,
                provider_visible,
            )
            .await;
    }
}

impl AnyToolResult {
    pub(crate) fn new(call_id: String, payload: ToolPayload, result: Box<dyn codex_tools::ToolOutput>) -> Self {
        Self {
            call_id,
            payload,
            result,
            model_projection: None,
            source_dependencies: None,
            code_mode_feedback: Vec::new(),
            operation_history: None,
            workspace_source_invalidated: false,
            provider_read_offer_eligible: false,
        }
    }

    pub(super) fn install_model_projection(
        &mut self,
        model_projection: Option<ModelToolProjection>,
        source_dependencies_override: Option<
            std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
        >,
    ) {
        self.source_dependencies = source_dependencies_override
            .or_else(|| {
                model_projection
                    .as_ref()
                    .map(|projection| projection.source_dependencies.clone())
            })
            .or_else(precomputed_projection_source_dependencies);
        self.model_projection = model_projection;
    }

    pub(crate) fn response(&self) -> ResponseInputItem {
        with_operation_history_notice(
            self.response_before_operation_history(),
            self.operation_history.as_ref(),
        )
    }

    pub(crate) fn cell_output_starved(&self) -> bool {
        self.model_projection.as_ref().is_some_and(ModelToolProjection::cell_output_starved)
    }

    pub(crate) fn take_cell_recovery_receipt(&mut self) -> Option<codex_protocol::models::ResponseItem> {
        self.model_projection.as_mut()?.deferred_cell_recovery.take()
    }

    pub(crate) fn response_before_operation_history(&self) -> ResponseInputItem {
        if let Some(projection) = self.model_projection.as_ref() {
            with_model_delivery_notice(
                projection.response(),
                self.result.model_delivery_notice(),
            )
        } else {
            self.result.to_response_item(&self.call_id, &self.payload)
        }
    }

    /// Register the final text only after both it and the producer's original
    /// canonical artifact have protected, independently recoverable identities.
    pub(crate) async fn reconcile_settled_history_candidate(&mut self, session: &Session) {
        if self.operation_history.is_none() || self.outcome_for_logging() != ToolOutputOutcome::Success {
            return;
        }
        let Some(mut candidate) = self.model_projection.as_ref().and_then(|p| p.candidate.clone()) else {
            return;
        };
        if !candidate.successful || !candidate.complete || !candidate.projection_eligible {
            return;
        }
        let response = self.response();
        if !matches!(&response, ResponseInputItem::FunctionCallOutput { .. } | ResponseInputItem::CustomToolCallOutput { .. })
            || !preserved_non_text_content(&response).is_empty()
        {
            return;
        }
        let delivered = history_output_text(&response)
            .unwrap_or_else(|| consolidated_history_output_text(&response));
        if delivered == candidate.bounded_model_output.as_str() {
            return;
        }
        if session.try_register_tool_artifact_origin(
            candidate.artifact_id.clone(), candidate.call_id.clone(),
            candidate.artifact_bytes, candidate.artifact_sha256.clone(),
        ).await.is_err() {
            return;
        }
        // The visible projection can already refer to the producer artifact.
        // Keep its selector space and source identity intact; the new archive
        // adds the final settlement and links to that protected original.
        let archive = CanonicalToolResult::json(serde_json::json!({
            "kind": "settled_tool_output",
            "delivered_output": delivered,
            "producer_artifact": {
                "artifact_id": candidate.artifact_id,
                "bytes": candidate.artifact_bytes,
                "sha256": candidate.artifact_sha256,
            },
        }));
        let artifact = crate::tools::command_output_artifact::create_tool_history_output_artifact(
            session.codex_home().await.as_path(), &session.thread_id.to_string(), &archive,
        ).await;
        let Some(artifact_id) = artifact.artifact_id() else { return; };
        if !artifact.complete || artifact.retained_bytes != archive.exact_bytes
            || !artifact.unavailable_ranges.is_empty() {
            return;
        }
        candidate.artifact_id = artifact_id;
        candidate.artifact_bytes = archive.exact_bytes;
        candidate.artifact_sha256 = archive.sha256;
        candidate.bounded_model_output = Arc::new(delivered);
        session.register_tool_history_candidate(candidate).await;
    }

    pub(crate) fn success_for_logging(&self) -> bool {
        self.result.success_for_logging()
    }

    pub(crate) fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.result.outcome_for_logging()
    }

    pub(crate) fn cancellation_result(&self, inline: &mut Value) -> Value {
        let result = self.result.code_mode_result(&self.payload);
        let children = inline.get_mut("cancelled_nested_calls").map(Value::take);
        match children {
            Some(mut children) => {
                // The cell text can already hold a nested result whole. Keep
                // every row and disposition, but not a second exact copy.
                if let Some(text) = result.as_str()
                    && let Some(calls) = children.get_mut("calls").and_then(Value::as_array_mut)
                {
                    for call in calls {
                        let command = call["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
                            && call["call_id"].is_string()
                            && call["call_id"] == call["outcome"]["result"]["operation_history"]["instance"]["call_id"];
                        let Some(settled) = call.pointer_mut("/outcome/result") else { continue };
                        let exact = settled.to_string();
                        if exact.len() < 512 {
                            continue;
                        }
                        if text.contains(&exact) {
                            *settled = serde_json::json!({
                                "see": "result text: outcome.result for this call_id"
                            });
                        } else if command {
                            // Match only the directory's known first-attempt projection.
                            // Retain the exact field needed to restore the native result.
                            let mut projected = settled.clone();
                            if projected.as_object_mut().is_some_and(codex_code_mode::omit_first_attempt_history)
                                && text.contains(&projected.to_string())
                            {
                                *settled = serde_json::json!({
                                    "see": "result text: outcome.result for this call_id plus operation_history here",
                                    "operation_history": settled["operation_history"],
                                });
                            }
                        }
                    }
                }
                let mut value = serde_json::json!({"result":result,"cancelled_nested_calls":children});
                if let Some(recovery) = inline.get("cell_failure_recovery")
                    && !result.as_str().is_some_and(|text| text.contains(&recovery.to_string()))
                {
                    // A clipped diagnostic cannot be the sole inspection route.
                    value["cell_failure_recovery"] = recovery.clone();
                }
                value
            }
            None => result,
        }
    }

    pub(crate) fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        self.result.outcome_context()
    }

    pub(crate) fn sampling_request_signal(&self) -> Option<serde_json::Value> {
        let mut signal = self.result.sampling_request_signal();
        if matches!(self.outcome_for_logging(), ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut) {
            let signal = signal.get_or_insert_with(|| serde_json::json!({}));
            let fingerprint = self.operation_history.as_ref()
                .and_then(|history| history.pointer("/instance/fingerprint"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("tool_failure.unclassified_instance.{}", self.call_id));
            signal["failure_signature"] = serde_json::json!(fingerprint);
        }
        let mut signal = signal?;
        if signal.get("command_evidence") != Some(&Value::Bool(true))
            || self.outcome_for_logging() != ToolOutputOutcome::Success
        {
            return Some(signal);
        }
        // Admission/dispatch owns these dependencies, including repaired commands.
        // Text equality without provenance cannot establish cross-tool equivalence.
        let Some(dependencies) = self
            .source_dependencies
            .as_ref()
            .filter(|set| !set.is_empty())
        else {
            // Unknown provenance prevents cross-action reuse, not progress.
            // The collector binds unscoped evidence to its action identity.
            return Some(signal);
        };
        let ToolPayload::Function { arguments } = &self.payload else {
            return Some(signal);
        };
        let arguments: Value = serde_json::from_str(arguments).ok()?;
        let identity = signal.get("semantic_evidence")?.clone();
        let mut scope = serde_json::json!({"dependencies": dependencies});
        // Dependencies identify sources, not which query/selection was observed.
        // Preserve that distinction even when two queries return identical text.
        // Only the command-field alias differs between the two shell routes;
        // output limits and observation deadlines do not create coverage.
        let mut operation = serde_json::Map::new();
        for key in ["program", "args", "script_body", "shell", "login", "tty"] {
            if let Some(value) = arguments.get(key) {
                operation.insert(key.to_string(), value.clone());
            }
        }
        if let Some(command) = arguments.get("cmd").or_else(|| arguments.get("command")) {
            operation.insert("command".to_string(), command.clone());
        }
        scope["operation"] = Value::Object(operation);
        signal["semantic_evidence"] = serde_json::json!({
            "source": "workspace-command",
            "scope": scope,
            "identity": identity,
        });
        Some(signal)
    }

    pub(crate) fn requires_canonical_artifact(&self) -> bool {
        self.result.requires_canonical_artifact()
    }

    /// Dispatcher-authenticated identity of retained canonical output. Storage
    /// alone does not imply unread evidence; the cell compares delivered coverage.
    pub(crate) fn canonical_delivery_artifact(&self) -> Option<(String, String, u64)> {
        let candidate = self.model_projection.as_ref()?.candidate.as_ref()?;
        Some((
            candidate.artifact_id.clone(),
            candidate.artifact_sha256.clone(),
            candidate.artifact_bytes,
        ))
    }

    pub(crate) fn projected_source_dependencies(
        &self,
    ) -> Option<&std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>> {
        self.source_dependencies.as_ref()
    }

    pub(crate) fn take_code_mode_feedback(&mut self) -> Vec<FunctionCallOutputContentItem> {
        std::mem::take(&mut self.code_mode_feedback)
    }

    pub(crate) fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        let mut receipts = self.result.deterministic_continuation_receipts();
        if let Some(receipt) = self
            .model_projection
            .as_ref()
            .and_then(|projection| projection.deterministic_continuation_receipt.clone())
        {
            receipts.push(receipt);
        }
        receipts
    }

    pub(crate) fn intrinsic_deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        let owner_drained_identity = self
            .owner_drained_continuation()
            .and_then(|continuation| continuation.receipt.runtime_identity());
        self.result
            .deterministic_continuation_receipts()
            .into_iter()
            .filter(|receipt| {
                owner_drained_identity
                    .as_ref()
                    .is_none_or(|identity| receipt.runtime_identity().as_ref() != Some(identity))
            })
            .collect()
    }

    pub(crate) fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.result.deterministic_continuation_owner_key()
    }

    pub(crate) fn owner_drained_continuation(&self) -> Option<PendingOwnerDrainedContinuation> {
        let result_content = self.result.deterministic_continuation_content();
        if !result_content.is_empty() {
            let mut receipts = self
                .result
                .deterministic_continuation_receipts()
                .into_iter();
            let receipt = receipts.next()?;
            if receipts.next().is_none() && valid_owner_drained_receipt(&receipt) {
                return Some(PendingOwnerDrainedContinuation {
                    preserved_content: result_content,
                    receipt,
                });
            }
        }
        let projection = self.model_projection.as_ref()?;
        let receipt = projection.deterministic_continuation_receipt.clone()?;
        if !valid_owner_drained_receipt(&receipt) {
            return None;
        }
        Some(PendingOwnerDrainedContinuation {
            preserved_content: (!projection.deterministic_continuation_content.is_empty())
                .then(|| projection.deterministic_continuation_content.clone())?,
            receipt,
        })
    }

    pub(crate) fn merge_owner_drained_continuations(
        &mut self,
        continuations: Vec<PendingOwnerDrainedContinuation>,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.model_projection
            .as_mut()
            .map_or_else(Vec::new, |projection| {
                projection.merge_owner_drained_continuations(continuations)
            })
    }

    pub(crate) fn into_response(self) -> ResponseInputItem {
        let response = if let Some(projection) = self.model_projection {
            with_model_delivery_notice(projection.into_response(), self.result.model_delivery_notice())
        } else {
            self.result.to_response_item(&self.call_id, &self.payload)
        };
        with_operation_history_notice(response, self.operation_history.as_ref())
    }


    pub(crate) fn code_mode_result_with_budget(
        self,
        budget: usize,
    ) -> (serde_json::Value, Option<serde_json::Value>) {
        (
            self.result.code_mode_result_with_budget(&self.payload, budget),
            self.operation_history.map(|history| {
                let projected = match crate::tools::operation_history::retry_advice_for_delivery(&history) {
                    std::borrow::Cow::Borrowed(_) => None,
                    std::borrow::Cow::Owned(view) => Some(view),
                };
                projected.unwrap_or(history)
            }),
        )
    }

    pub(crate) fn code_mode_failure_is_error(&self) -> bool {
        self.result.code_mode_failure_is_error()
    }
}

/// Materialize the model-visible representation for a terminal result owned by
/// the cancellation path. That path deliberately bypasses post-tool hooks and
/// the ordinary registry finish notification, but it still owes the same
/// projection attribution as every other accepted tool call.
pub(crate) async fn record_synthetic_terminal_attempt(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
    dispatch_state: &ToolDispatchState,
) {
    use codex_protocol::tool_failure::ToolFailureCode;

    let Some(mut failure) = result.result.tool_failure().filter(|failure|
        matches!(failure.code, ToolFailureCode::Cancelled | ToolFailureCode::TimedOut))
    else {
        return;
    };
    let cause = invocation.source.cancellation_cause();
    if let Some(started) = dispatch_state.cancelled_nested_attempt(cause.clone()) {
        if let Some(history) = dispatch_state.settled_history(&result.call_id) {
            // The existing registry path already recorded a known settlement.
            result.operation_history = Some(history.clone());
        } else {
            let mut attempt = started.clone();
            // Carry the real cleanup facts and handles without implying that
            // reaching the handler boundary established any external effects.
            let outcome = if cause == Some(codex_code_mode::CancellationCause::NestedDeadline) {
                failure.code = ToolFailureCode::TimedOut;
                ToolOutputOutcome::TimedOut
            } else {
                result.outcome_for_logging()
            };
            attempt.settle_outcome(outcome, Some(failure));
            result.operation_history = Some(invocation.session.record_operation_attempt(attempt).await);
        }
    } else {
        let mut attempt = crate::tools::operation_history::capture(invocation, None, None).await;
        // Cancellation may have interrupted a rewriting hook. Preserve the
        // requested parameters, but never certify them as the executed input.
        attempt.mark_requested_input();
        crate::tools::operation_history::settle_output(&mut attempt, result);
        result.operation_history = Some(invocation.session.record_operation_attempt(attempt).await);
    }
}

pub(crate) async fn install_synthetic_terminal_projection(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
) {
    let parsed_function_arguments = ParsedFunctionArguments::from_payload(&invocation.payload);
    let provider_visible = projection_is_provider_visible(&invocation.source);
    let phase_started = Instant::now();
    let model_projection = match prepare_model_projection(
        invocation,
        result,
        parsed_function_arguments.as_ref(),
        /*source_dependencies_override*/ None,
        /*force_inline_carrier*/ false,
        /*track_for_admission*/ false,
    )
    .await
    {
        Some(input) => project_model_output(input).await,
        None => None,
    };
    record_lifecycle_phase(invocation, super::LifecyclePhase::Projection, phase_started);
    if let Some(projection) = &model_projection {
        projection.record_facts(invocation, provider_visible).await;
    }
    result.install_model_projection(model_projection, /*source_dependencies_override*/ None);
}
