//! Authorize the source, select retained bytes and settle the recovery observation.
//! Delivery owns envelope fitting and projection, not access to the artifact.

use crate::FunctionCallError;
use crate::digest_writer::DigestWriter;
use crate::tools::command_output_artifact::RECOVERY_AGGREGATE_TOKEN_CEILING;
use crate::tools::command_output_artifact::ReadToolOutputError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::command_output_artifact::load_tool_output_snapshot_cancellable;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use spec::ITEM_LANGUAGES;
use spec::READ_TOOL_OUTPUT_MAX_BYTES;
use spec::READ_TOOL_OUTPUT_MAX_SELECTORS;
use spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use spec::READ_TOOL_OUTPUT_TOOL_NAME;
use spec::create_read_tool_output_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_conversation::tool_history::EvidenceAttribution;
use codex_protocol::artifact::script_pages;
use codex_tool_artifacts::HistoricalAuthenticity;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

mod delivery;
mod ownership;
pub(crate) mod spec;

use delivery::ReadToolOutputToolOutput;
use delivery::drain_recovery_snapshot_for_delivery;
use delivery::exact_code_mode_recovery_receipt;
use delivery::recovery_tool_output;
use delivery::snapshot_envelope;

use ownership::audit_evidence_handle;
use ownership::missing_artifact_error;
pub(crate) use ownership::route_audit_to_readable_owner;
pub(super) use ownership::thread_confined_artifact_error;

const DEFAULT_LINE_COUNT: usize = 200;
// A nested result is serialized into a code-mode cell and then into the outer
// exec result. Reserve enough space for that outer envelope so a fitting exact
// recovery cannot be recursively truncated into another artifact.
const CODE_MODE_RECOVERY_WRAPPER_RESERVE_TOKENS: usize = 1_000;
const CODE_MODE_RECOVERY_TOKEN_CEILING: usize =
    codex_utils_output_truncation::DEFAULT_SUCCESS_OUTPUT_TOKENS
        .saturating_sub(CODE_MODE_RECOVERY_WRAPPER_RESERVE_TOKENS);

pub(crate) use codex_tool_artifacts::recovery::DrainedRecoveryTransaction;
use codex_tool_artifacts::recovery::recovery_call_succeeded;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadToolOutputArgs {
    artifact_id: String,
    source_thread_id: Option<codex_protocol::ThreadId>,
    #[serde(default)]
    audit_only: bool,
    #[serde(default)]
    selectors: Option<Vec<ToolOutputSelector>>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    cell_recovery: bool,
}

pub struct ReadToolOutputHandler;

impl ToolExecutor<ToolInvocation> for ReadToolOutputHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_read_tool_output_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            handle_read_tool_output(invocation).await.map_err(settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ReadToolOutputHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }

    fn terminal_failure_reuse(&self) -> crate::tools::registry::TerminalFailureReuse {
        crate::tools::registry::TerminalFailureReuse::RequestRevisionAndJsonSyntax
    }
}

enum RecoveryPhase {
    Arguments,
    Authorization,
    MetadataAudit,
    Selectors,
    CommandSelection,
    CommandDelivery,
    SnapshotLoad,
    Selection,
    Delivery,
}

enum RecoverySettlement {
    Abandoned,
    Returned,
    Failed,
}

#[derive(Clone, Copy, Default)]
struct ObservedSelection {
    successful: bool,
    complete: bool,
    retained_artifact_complete: bool,
}

struct RecoveryAttemptObservation<'a> {
    timing: &'a codex_turn_timing::turn_timing::TurnTimingState,
    thread_id: &'a codex_protocol::ThreadId,
    turn_id: &'a str,
    call_id: &'a str,
    source_thread_id: codex_protocol::ThreadId,
    artifact_id: String,
    started: std::time::Instant,
    phase: RecoveryPhase,
    settlement: RecoverySettlement,
    audit_only: bool,
    source: &'a ToolCallSource,
    selection: Option<ObservedSelection>,
    requested_selectors: serde_json::Value,
    prior_evidence: serde_json::Value,
    selected_identity: serde_json::Value,
    native_response_bytes: Option<u64>,
}

impl Drop for RecoveryAttemptObservation<'_> {
    fn drop(&mut self) {
        let ended = std::time::Instant::now();
        let phase = match self.phase {
            RecoveryPhase::Arguments => "arguments",
            RecoveryPhase::Authorization => "authorization",
            RecoveryPhase::MetadataAudit => "metadata_audit",
            RecoveryPhase::Selectors => "selectors",
            RecoveryPhase::CommandSelection => "command_selection",
            RecoveryPhase::CommandDelivery => "command_delivery",
            RecoveryPhase::SnapshotLoad => "snapshot_load",
            RecoveryPhase::Selection => "selection",
            RecoveryPhase::Delivery => "delivery",
        };
        // Completion describes returning an output, not selection success.
        let (settlement, completed) = match self.settlement {
            RecoverySettlement::Abandoned => ("abandoned", false),
            RecoverySettlement::Returned => ("returned", true),
            RecoverySettlement::Failed => ("failed", false),
        };
        let delivery_scope = match self.source {
            ToolCallSource::Direct => "direct",
            ToolCallSource::CodeMode { .. } => "code_mode",
        };
        let selection = self.selection.unwrap_or_default();
        if !self.audit_only {
            self.timing.record_artifact_recovery(self.call_id, self.started, ended, serde_json::json!({
                "artifact_id":self.artifact_id, "source_thread_id":self.source_thread_id,
                "phase":phase, "completed":completed, "settlement":settlement,
                "selection_observed":self.selection.is_some(),
                "selection_successful":selection.successful,
                "selection_complete":selection.complete,
                "retained_artifact_complete":selection.retained_artifact_complete,
                "delivery_scope":delivery_scope, "model_delivery_verified":false,
                "requested_selectors":self.requested_selectors,
                "prior_evidence":self.prior_evidence,
                "selected_identity":self.selected_identity,
                "native_response_bytes":self.native_response_bytes,
                "response_scope":"final native selection JSON including inspection metadata, before model projection; not model-visible tokens",
            }));
        }
        tracing::info!(event.name = "codex.tool_output_recovery.attempt_finished",
            thread_id = %self.thread_id, turn_id = self.turn_id, call_id = self.call_id,
            source_thread_id = %self.source_thread_id, artifact_id = self.artifact_id.as_str(),
            phase = phase, completed = completed, settlement = settlement,
            delivery_scope = delivery_scope,
            selection_observed = self.selection.is_some(),
            selection_successful = selection.successful,
            selection_complete = selection.complete,
            retained_artifact_complete = selection.retained_artifact_complete,
            model_delivery_verified = false,
            requested_selectors_json = %self.requested_selectors,
            prior_evidence_json = %self.prior_evidence,
            native_response_bytes = self.native_response_bytes,
            elapsed_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX),
            elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "output recovery attempt settled (including failed and abandoned attempts)");
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter("codex.tool_output_recovery.attempt", 1,
                &[("phase", phase), ("completed", if completed { "true" } else { "false" })]);
        }
    }
}

// This handler only observes retained bytes. Settled legacy read failures do
// not leave user mutations to reconcile; preserve any explicit owner contract.
pub(super) fn settled_recovery_failure(error: FunctionCallError) -> FunctionCallError {
    match error {
        FunctionCallError::RespondToModel(message) => FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::Failed, message,
            ).with_completed_execution(),
        ),
        other => other,
    }
}

async fn handle_read_tool_output(
    invocation: ToolInvocation,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    let mut attempt = RecoveryAttemptObservation {
        timing: &invocation.step_context.turn.turn_timing_state,
        thread_id: &invocation.session.thread_id,
        turn_id: &invocation.step_context.turn.sub_id,
        call_id: &invocation.call_id,
        source_thread_id: invocation.session.thread_id,
        artifact_id: String::new(),
        started: std::time::Instant::now(),
        phase: RecoveryPhase::Arguments,
        settlement: RecoverySettlement::Abandoned,
        audit_only: false,
        source: &invocation.source,
        selection: None,
        requested_selectors: serde_json::Value::Null,
        prior_evidence: serde_json::Value::Null,
        selected_identity: serde_json::Value::Null,
        native_response_bytes: None,
    };
    let result = select_and_deliver(&invocation, &mut attempt).await;
    attempt.settlement = match &result {
        Ok(_) => RecoverySettlement::Returned,
        Err(_) => RecoverySettlement::Failed,
    };
    result
}

async fn select_and_deliver(
    invocation: &ToolInvocation,
    attempt: &mut RecoveryAttemptObservation<'_>,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    let ToolPayload::Function { arguments } = &invocation.payload else {
        return Err(FunctionCallError::RespondToModel(
            "read_tool_output received unsupported payload".to_string(),
        ));
    };
    let args = parse_read_tool_output_args(arguments)?;
    attempt.audit_only = args.audit_only;
    let source_thread_id = args.source_thread_id.unwrap_or(invocation.session.thread_id);
    attempt.source_thread_id = source_thread_id;
    // Do not put arbitrary malformed argument text into diagnostic logs.
    attempt.artifact_id = args.artifact_id
        .parse::<crate::tools::command_output_artifact::ToolOutputArtifactId>()
        .ok()
        .map(|id| id.to_string())
        .filter(|id| id == &args.artifact_id)
        .unwrap_or_default();
    attempt.phase = RecoveryPhase::Authorization;
    let foreign_source = source_thread_id != invocation.session.thread_id;
    if foreign_source {
        // Possession of a child-private ID is not authority. Verify persisted
        // spawn lineage, without waking or asking the producer to run again.
        let subtree = invocation.session.services.agent_control
            .list_live_agent_subtree_thread_ids(invocation.session.thread_id).await
            .map_err(|error| FunctionCallError::RespondToModel(format!("cannot authorize artifact owner: {error}")))?;
        if !subtree.contains(&source_thread_id) {
            return Err(FunctionCallError::RespondToModel("source_thread_id must name this thread or its verified descendant; peer/ancestor/unrelated artifacts remain private".into()));
        }
    }
    if args.audit_only {
        if args.selectors.is_some() || args.max_bytes.is_some() || args.cell_recovery
        {
            return Err(FunctionCallError::RespondToModel(
                "audit_only cannot be combined with content selectors or delivery controls; no content was read".into(),
            ));
        }
        attempt.phase = RecoveryPhase::MetadataAudit;
        return audit_evidence_handle(invocation, &args.artifact_id, source_thread_id).await;
    }
    attempt.phase = RecoveryPhase::Selectors;
    let selectors = resolved_selectors(&args)?;
    attempt.requested_selectors = serde_json::to_value(&selectors).unwrap_or_default();
    if !foreign_source {
        attempt.prior_evidence = invocation.session.tool_history_recovery_context(&args.artifact_id).await;
    }
    let code_mode_recovery = matches!(&invocation.source, ToolCallSource::CodeMode { .. });
    let delivery_policy = if code_mode_recovery {
        None
    } else {
        let policy: codex_protocol::protocol::TruncationPolicy =
            invocation.step_context.turn.model_info.truncation_policy.into();
        let limit = invocation
            .step_context
            .model_output_token_limit(&invocation.session, policy.token_budget())
            .await;
        Some(match policy {
            codex_protocol::protocol::TruncationPolicy::Bytes(bytes) => {
                codex_protocol::protocol::TruncationPolicy::Bytes(bytes.min(limit.saturating_mul(4)))
            }
            codex_protocol::protocol::TruncationPolicy::Tokens(_) => {
                codex_protocol::protocol::TruncationPolicy::Tokens(limit)
            }
        })
    };
    let max_bytes = resolved_max_bytes(args.max_bytes, code_mode_recovery)?;
    // Fit the actual escaped response, rather than charging every source byte
    // the worst-case expansion. ASCII logs can use the requested script budget.
    let command_delivery_limit = delivery_policy.as_ref().map_or(
        READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
        codex_protocol::protocol::TruncationPolicy::byte_budget,
    );
    let mut command_limit = max_bytes;
    let mut search_wire_limit = command_delivery_limit;
    let mut command_identity = None;
    // Oversized envelope of the previous attempt, and whether that attempt was
    // already the halving retry after a cut that did not shrink the envelope.
    let mut previous_envelope = usize::MAX;
    let mut halved_after_stall = false;
    attempt.phase = RecoveryPhase::CommandSelection;
    loop {
        let Some((mut output, origin)) = crate::tools::command_output_artifact::capture::read_command_log_with_origin(
            invocation.step_context.turn.config.codex_home.as_path(),
            &source_thread_id.to_string(), &args.artifact_id,
            &selectors, command_limit, search_wire_limit, Some(&invocation.cancellation_token),
        ).await.map_err(|error| FunctionCallError::RespondToModel(error.for_model()))? else {
            if command_identity.is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "Command log disappeared while fitting recovery; no mixed page was delivered.".into(),
                ));
            }
            break;
        };
        if args.source_thread_id.is_some() { output["source_thread_id"] = serde_json::json!(source_thread_id); }
        let identity = (output["canonical_sha256"].clone(), output["canonical_bytes"].clone());
        if command_identity.as_ref().is_some_and(|previous| previous != &identity) {
            return Err(FunctionCallError::RespondToModel(
                "Command log identity changed while fitting recovery; no mixed page was delivered.".into(),
            ));
        }
        // A command stream is not a generic tool-history receipt. Only
        // use the finalized log's producer, and only for same-thread timing.
        if !foreign_source {
            let prior = &attempt.prior_evidence;
            let origin = origin.filter(|call| {
                if command_identity.is_none() {
                    prior["reference_status"] == EvidenceAttribution::Unknown.as_str()
                        && prior["origin_call_id"].is_null()
                } else {
                    prior["origin_call_id"].as_str() == Some(call.as_str())
                }
            });
            let status = if origin.is_some() { EvidenceAttribution::Recorded } else { EvidenceAttribution::Unknown };
            attempt.prior_evidence = serde_json::json!({
                "artifact_id":args.artifact_id, "reference_status":status.as_str(),
                "origin_call_id":origin, "canonical_bytes":output["canonical_bytes"],
                "canonical_sha256":output["canonical_sha256"],
                "availability_scope":"finalized command capture only; not provider exposure or authentication",
            });
        }
        command_identity = Some(identity);
        let model_value = (!code_mode_recovery).then(|| {
            codex_code_mode::model_visible_tool_result(
                &ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME), &output,
            ).unwrap_or_else(|| output.clone())
        });
        let delivered = model_value.as_ref().unwrap_or(&output);
        let envelope_bytes = script_pages::serialized_len(delivered).map_err(|error|
            FunctionCallError::RespondToModel(format!("failed to serialize command recovery: {error}"))
        )?;
        let success = output["results"].as_array().is_some_and(|results|
            results.iter().all(|row| ToolOutputSelectorResult::row_status(row) == Some(ToolOutputSelectorStatus::Ok)));
        attempt.selection = Some(ObservedSelection {
            successful: success,
            complete: output["complete"] == true,
            retained_artifact_complete: output["retained_artifact_complete"] == true,
        });
        if envelope_bytes > command_delivery_limit {
            let has_source = output["results"].as_array().is_some_and(|results|
                results.iter().any(|result| ["text", "data_base64"].iter().any(|key|
                    result[*key].as_str().is_some_and(|text| !text.is_empty()))
                    || matches!(result["selector"]["kind"].as_str(), Some("structured" | "search")) && result["value"].is_object()));
            // Every retry rereads the log and reruns its searches/extraction.
            // A proportional cut can miss a whole row/line boundary, so halve
            // once when the envelope did not shrink; if that also fails, the
            // excess is metadata or an already minimal search/structured page.
            let shrunk = envelope_bytes < previous_envelope;
            let smaller = if shrunk {
                command_limit.saturating_mul(command_delivery_limit) / envelope_bytes.max(1)
            } else {
                command_limit / 2
            };
            // Fixed metadata can make a ratio arbitrarily close to one.
            let smaller = smaller.min(command_limit - command_limit.div_ceil(4));
            if !has_source
                || (!shrunk && halved_after_stall)
                || smaller == 0
                || invocation.cancellation_token.is_cancelled()
            {
                return Err(FunctionCallError::RespondToModel(
                    "Command recovery cannot fit this delivery budget; request fewer selectors or use bounded byte reads of the saved log.".into(),
                ));
            }
            halved_after_stall = !shrunk;
            previous_envelope = envelope_bytes;
            // Selector context can shrink even when source demand is tiny.
            // Reduce both independent pools on an oversized mixed envelope.
            search_wire_limit = search_wire_limit.saturating_mul(command_delivery_limit)
                / envelope_bytes.max(1);
            command_limit = smaller;
            continue;
        }
        // A bounded command page can account for literal bytes without
        // discharging the separate semantic recovery obligation.
        let retained = output["retained_artifact_complete"] == true;
        let complete = success && retained && output["complete"] == true;
        let receipt = retained
            .then(|| super::read_file::native_read_measurement(
                &output, &serde_json::json!({"artifact":args.artifact_id, "thread":source_thread_id}),
            )).flatten();
        let evidence = if let Some(receipt) = receipt.as_ref().filter(|_| complete) {
            // Search context lives under hydrated_ranges, not the top-level
            // selector. Only measured bodies cover bytes. A search page also
            // supplies a query observation, even when there were no matches.
            let mut values = Vec::new();
            for row in output["results"].as_array().into_iter().flatten() {
                if row["selector"]["kind"] != "search" { continue; }
                let value = &row["value"];
                let mut digest = Sha256::new();
                if serde_json::to_writer(DigestWriter(&mut digest), &(
                    &value["query"], &value["regex"], &row["selector"]["case_insensitive"],
                    &value["start_byte"], &value["matches"], &value["total_matches"],
                    &value["coverage_complete"], &value["search_exhausted"],
                )).is_ok() {
                    values.push(hex::encode(digest.finalize()));
                }
            }
            values.sort_unstable();
            values.dedup();
            Some(serde_json::json!({
                "source":"artifact", "scope":output["artifact_id"],
                "identity":{"sha256":output["canonical_sha256"], "ranges":receipt["ranges"], "values":values},
            }))
        } else {
            // Mixed structured selections may lack a whole-packet measurement.
            // Preserve independently delivered literal spans in that case.
            complete.then(|| output["results"].as_array()).flatten()
                .map(|results| results.iter().filter_map(|result| {
                    if !result["text"].is_string() && !result["data_base64"].is_string() {
                        return None;
                    }
                    let (start, end) = super::read_file::canonical_range(result)?;
                    (end <= output["canonical_bytes"].as_u64()?)
                        .then(|| serde_json::json!([start, end]))
                }).collect::<Vec<_>>())
                .filter(|ranges| !ranges.is_empty())
                .map(|ranges| serde_json::json!({
                    "source": "artifact", "scope": output["artifact_id"],
                    "identity": {"sha256": output["canonical_sha256"], "ranges": ranges},
                }))
        };
        attempt.selected_identity = evidence.as_ref().map(|evidence| evidence["identity"].clone())
            .or_else(|| receipt.as_ref().map(|receipt|
                serde_json::json!({"sha256":receipt["contentSha256"], "ranges":receipt["ranges"]})))
            .unwrap_or_default();
        attempt.phase = RecoveryPhase::CommandDelivery;
        let mut result = JsonToolOutput::with_success(output, Some(success))
            .with_code_mode_failure_as_data();
        if evidence.is_some() || receipt.is_some() {
            let mut signal = evidence.map(crate::tools::context::semantic_evidence_sampling_signal)
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(receipt) = receipt { signal["native_read"] = receipt; }
            result = result.with_sampling_request_signal(signal);
        }
        if let Some(model_value) = model_value {
            result = result.with_model_value(model_value);
        }
        crate::tools::context::ensure_exact_model_delivery(&result, invocation)?;
        // Only the script budget was fitted against the native result itself.
        attempt.native_response_bytes = if code_mode_recovery {
            Some(envelope_bytes as u64)
        } else {
            script_pages::serialized_len(result.value()).ok().map(|bytes| bytes as u64)
        };
        record_recovery_metrics(invocation);
        allow_cell_recovery(invocation, &args, &result);
        return Ok(boxed_tool_output(result));
    }
    let mut action_bounds_digest = Sha256::new();
    serde_json::to_writer(DigestWriter(&mut action_bounds_digest), &selectors).map_err(|err| {
        FunctionCallError::RespondToModel(format!("failed to serialize recovery selectors: {err}"))
    })?;
    let action_bounds_hash = hex::encode(action_bounds_digest.finalize());
    // JavaScript consumes exact data before choosing what to print. Coupling
    // this selection to its display budget makes a small summary require extra
    // recovery calls. Scripts automatically drain within the fixed payload cap;
    // direct reads and explicit smaller budgets retain display-sized caps.
    let token_ceiling = if let Some(policy) = delivery_policy {
        RECOVERY_AGGREGATE_TOKEN_CEILING.min(policy.token_budget())
    } else if max_bytes > READ_TOOL_OUTPUT_MAX_BYTES {
        // Approximate token costs use UTF-8 bytes / 4. Leave ample space for
        // escaping, continuation metadata and the retry-avoidance margin.
        script_pages::CONTENT_BYTES / 4
    } else {
        CODE_MODE_RECOVERY_TOKEN_CEILING
    };
    attempt.phase = RecoveryPhase::SnapshotLoad;
    let snapshot = match load_tool_output_snapshot_cancellable(
        invocation.step_context.turn.config.codex_home.as_path(),
        &source_thread_id.to_string(),
        &args.artifact_id,
        &invocation.cancellation_token,
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(ReadToolOutputError::Expired) => {
            let message =
                missing_artifact_error(invocation, &args.artifact_id, source_thread_id).await;
            return Err(FunctionCallError::RespondToModel(message));
        }
        Err(err) => return Err(FunctionCallError::RespondToModel(err.for_model())),
    };
    // The persisted counter keeps its "reread" name but has artifact-read
    // semantics: one per call that loaded the artifact snapshot, whether or not
    // its selections succeed or repeat earlier deliveries. Prior delivery is
    // tracked only by the session's tool-history recovery ledger.
    invocation.step_context.turn.turn_timing_state.record_tool_output_artifact_reread();
    attempt.phase = RecoveryPhase::Selection;
    let requested_owner = args.source_thread_id;
    let transaction = drain_recovery_snapshot_for_delivery(
        &snapshot,
        selectors,
        token_ceiling,
        max_bytes,
        &invocation.cancellation_token,
        delivery_policy,
        requested_owner,
    )
    .await
    .map_err(|err| FunctionCallError::RespondToModel(err.for_model()))?;
    let DrainedRecoveryTransaction {
        output,
        drained_continuation_pages,
        continuation_stop,
    } = &transaction;
    // Typed overflow reports an incomplete selection without losing retained
    // evidence. Recovery bypasses recursive spilling, and a direct recovery is
    // exempt from generic re-projection, so this delivery is never truncated
    // again. An in-cell recovery reaches the model only through its cell's
    // output budget; that delivery attributes any re-truncation.
    // Direct reads and in-cell transactions have separate timing contracts.
    // Only direct recovery marks a following provider tool-result generation.
    // Automatic continuation pages are tracked separately by the transaction.
    record_recovery_metrics(invocation);

    let exact_recovery_receipt = exact_code_mode_recovery_receipt(
        code_mode_recovery,
        output,
        action_bounds_hash,
        *drained_continuation_pages,
    );
    let successful = recovery_call_succeeded(output, continuation_stop.as_ref());
    let evidence = output.delivered_evidence().map(|identity| {
        serde_json::json!({
            "source": "artifact",
            "scope": output.artifact_id,
            "identity": identity,
        })
    });
    attempt.selected_identity = evidence.as_ref().map(|evidence| evidence["identity"].clone()).unwrap_or_default();
    let mut selectors = output.delivered_ranges().into_iter().map(|(start, end)|
        serde_json::json!({"kind":"bytes", "start":start, "end":end, "source_inspection":false})
    ).collect::<Vec<_>>();
    let source_bytes = output.canonical_bytes;
    let source_sha256 = output.canonical_sha256.clone();
    // A complete root JSON value is full report acquisition, but not exact
    // source spelling. Keep it separate from byte/source-inspection coverage.
    if successful && output.complete && output.results.iter().any(|result| {
        result.status == ToolOutputSelectorStatus::Ok && result.complete && result.value.is_some()
            && matches!(&result.selector, ToolOutputSelector::JsonPointer { pointer } if pointer.is_empty())
    }) {
        selectors.push(serde_json::json!({"kind":"json_pointer", "pointer":"", "semantic_value":true}));
    }
    let output = snapshot_envelope(&snapshot, &transaction, requested_owner).map_err(|err| {
        FunctionCallError::RespondToModel(format!("failed to serialize recovery result: {err}"))
    })?;
    attempt.selection = Some(ObservedSelection {
        successful,
        complete: output["complete"] == true,
        retained_artifact_complete: output["retained_artifact_complete"] == true,
    });
    let inspection_delivery = successful
        && !foreign_source
        && snapshot.authenticity() == HistoricalAuthenticity::Authenticated
        && !invocation.cancellation_token.is_cancelled();
    let acquired = if inspection_delivery {
        super::read_file::source_inspection_selectors(&output).unwrap_or_default()
    } else { Vec::new() };
    let acquired_source_bytes = !acquired.is_empty();
    selectors.extend(acquired);
    let prior = &attempt.prior_evidence;
    let origin_call_id = prior["origin_call_id"].as_str().filter(|call| {
        !call.is_empty() && !foreign_source
            && snapshot.authenticity() == HistoricalAuthenticity::Authenticated
            && prior["reference_status"] == EvidenceAttribution::Recorded.as_str()
            && prior["artifact_id"] == args.artifact_id
            && prior["canonical_bytes"] == source_bytes && prior["canonical_sha256"] == source_sha256
    });
    let mut inner = recovery_tool_output(output, successful, evidence.clone(), origin_call_id);
    attempt.phase = RecoveryPhase::Delivery;
    crate::tools::context::ensure_exact_model_delivery(&inner, invocation)?;
    if (evidence.is_some() || !selectors.is_empty()) && !foreign_source {
        invocation.session.record_tool_history_recovery(
            args.artifact_id.clone(), invocation.call_id.clone(), selectors,
        ).await;
    }
    if acquired_source_bytes {
        let proof = super::read_file::completed_source_inspection_evidence(
            invocation, &args.artifact_id, source_bytes, &source_sha256,
        ).await;
        if !matches!(&proof, Ok(None)) {
            let mut output = inner.value().clone();
            let mut projected = codex_code_mode::model_visible_tool_result(
                &ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME), &output,
            ).unwrap_or_else(|| output.clone());
            super::read_file::attach_source_inspection_evidence(&mut output, &mut projected, proof, invocation);
            inner = recovery_tool_output(output, successful, evidence, origin_call_id).with_model_value(projected);
        }
    }
    attempt.native_response_bytes = script_pages::serialized_len(inner.value()).ok().map(|bytes| bytes as u64);
    allow_cell_recovery(invocation, &args, &inner);
    Ok(boxed_tool_output(ReadToolOutputToolOutput {
        inner,
        exact_recovery: exact_recovery_receipt,
    }))
}

// Command logs and immutable snapshots may both recover an omitted cell
// packet. Only that explicit control raises the cell's bounded display budget.
fn allow_cell_recovery(invocation: &ToolInvocation, args: &ReadToolOutputArgs, output: &JsonToolOutput) {
    if args.cell_recovery
        && let ToolCallSource::CodeMode { cell_id, .. } = &invocation.source
    {
        let tokens = codex_utils_output_truncation::model_token_count(&output.value().to_string());
        invocation.session.services.code_mode_service.raise_output_budget(cell_id, tokens);
    }
}

fn record_recovery_metrics(invocation: &ToolInvocation) {
    let in_cell = matches!(&invocation.source, ToolCallSource::CodeMode { .. });
    invocation
        .step_context
        .turn
        .turn_timing_state
        .record_tool_output_recovery(in_cell, /*retruncation_count*/ 0);
    if let ToolCallSource::CodeMode { cell_id, .. } = &invocation.source {
        invocation
            .session
            .services
            .code_mode_service
            .record_packet_tool_output_recovery(cell_id);
    }
}

fn parse_read_tool_output_args(arguments: &str) -> Result<ReadToolOutputArgs, FunctionCallError> {
    parse_arguments(arguments).map_err(|err| match err {
        FunctionCallError::Structured(mut failure) => {
            let detail = failure
                .message
                .strip_prefix("failed to parse function arguments: ")
                .unwrap_or(&failure.message);
            let detail = file_only_selector_hint(arguments).unwrap_or_else(|| detail.to_string());
            failure.message = format!(
                "failed to parse read_tool_output arguments: {detail}. Consult the advertised read_tool_output schema."
            );
            FunctionCallError::Structured(failure)
        }
        err => err,
    })
}

/// Shared by the handler and code-mode argument preflight, which otherwise
/// reports only the schema's accepted selector kinds.
pub(crate) fn file_only_selector_hint(arguments: &str) -> Option<String> {
    file_only_selector_kind(arguments).map(|kind| format!(
        concat!(
            "`{kind}` selectors are read_file-only; ",
            "snapshots take bytes, lines, tail, section, json_pointer, structured or search selectors. ",
            "On a {ITEM_LANGUAGES}, Markdown or TOML snapshot saved with structure, select {{\"kind\":\"section\",\"id\":\"outline\"}} for item IDs, then {{\"kind\":\"section\",\"id\":\"<item id>\"}}; ",
            "otherwise search or select lines here, or use read_file on the current file",
        ),
        kind = kind,
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    ))
}

/// read_file resolves names and lines through its outline parser, which needs
/// the file path; a snapshot retains only that parser's section IDs. Name the
/// equivalent section selector instead of an unknown-variant error.
fn file_only_selector_kind(arguments: &str) -> Option<&'static str> {
    let arguments: Value = serde_json::from_str(arguments).ok()?;
    arguments["selectors"]
        .as_array()?
        .iter()
        .find_map(|selector| match selector["kind"].as_str()? {
            "symbol" => Some("symbol"),
            "enclosing" => Some("enclosing"),
            _ => None,
        })
}

fn resolved_selectors(
    args: &ReadToolOutputArgs,
) -> Result<Vec<ToolOutputSelector>, FunctionCallError> {
    if let Some(selectors) = &args.selectors {
        if selectors.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "selectors must contain at least one selector".to_string(),
            ));
        }
        if selectors.len() > READ_TOOL_OUTPUT_MAX_SELECTORS {
            return Err(FunctionCallError::RespondToModel(format!(
                "selectors may contain at most {READ_TOOL_OUTPUT_MAX_SELECTORS} entries"
            )));
        }
        return Ok(selectors.clone());
    }
    Ok(vec![ToolOutputSelector::Lines {
        start: 1,
        end: DEFAULT_LINE_COUNT,
    }])
}

fn resolved_max_bytes(max_bytes: Option<usize>, code_mode: bool) -> Result<usize, FunctionCallError> {
    let limit = if code_mode { READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES } else { READ_TOOL_OUTPUT_MAX_BYTES };
    match max_bytes {
        Some(0) => Err(FunctionCallError::RespondToModel(format!(
            "max_bytes must be between 1 and {READ_TOOL_OUTPUT_MAX_BYTES}"
        ))),
        Some(bytes) => Ok(bytes.min(limit)),
        None => Ok(limit),
    }
}

