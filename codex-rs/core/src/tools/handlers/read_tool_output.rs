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
use spec::READ_TOOL_OUTPUT_MAX_BYTES;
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
use sha2::Digest;
use sha2::Sha256;

mod arguments;
mod attempt;
mod delivery;
mod ownership;
mod recovery_result;
pub(crate) mod spec;

use crate::tools::handlers::read_tool_output::recovery_result::ReadToolOutputToolOutput;
use delivery::drain_recovery_snapshot_for_delivery;
use crate::tools::handlers::read_tool_output::recovery_result::exact_code_mode_recovery_receipt;
use crate::tools::handlers::read_tool_output::recovery_result::recovery_tool_output;
use delivery::snapshot_envelope;

use ownership::audit_evidence_handle;
use ownership::missing_artifact_error;
use ownership::readable_owner;
pub(crate) use ownership::route_audit_to_readable_owner;

const COMMAND_LOG_DISAPPEARED: &str =
    "Command log disappeared while fitting recovery; no mixed page was delivered.";
const COMMAND_LOG_CHANGED: &str =
    "Command log identity changed while fitting recovery; no mixed page was delivered.";
const COMMAND_CAPTURE_SCOPE: &str =
    "finalized command capture only; not provider exposure or authentication";
const COMMAND_RECOVERY_OVER_BUDGET: &str =
    "These selectors and their records do not fit one delivery. Send fewer of them to the same artifact; for one that does not fit alone, select bytes of the same log.";

// A nested result is serialized into a code-mode cell and then into the outer
// exec result. Reserve enough space for that outer envelope so a fitting exact
// recovery cannot be recursively truncated into another artifact.
const CODE_MODE_RECOVERY_WRAPPER_RESERVE_TOKENS: usize = 1_000;
const CODE_MODE_RECOVERY_TOKEN_CEILING: usize =
    codex_utils_output_truncation::DEFAULT_SUCCESS_OUTPUT_TOKENS
        .saturating_sub(CODE_MODE_RECOVERY_WRAPPER_RESERVE_TOKENS);

pub(crate) use codex_tool_artifacts::recovery::DrainedRecoveryTransaction;
use codex_tool_artifacts::recovery::recovery_call_succeeded;
pub(crate) use arguments::argument_hint;
pub(crate) use arguments::validate_read_tool_output_arguments;
pub(super) use crate::tools::handlers::refusals::settled_recovery_failure;
use arguments::ReadToolOutputArgs;
use arguments::parse_read_tool_output_args;
use arguments::resolved_max_bytes;
use arguments::resolved_selectors;
use attempt::ObservedSelection;
use attempt::RecoveryAttemptObservation;
use attempt::RecoveryPhase;
use attempt::RecoverySettlement;
use attempt::record_recovery_metrics;
use ownership::authorize_owner;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
    let mut args = parse_read_tool_output_args(arguments)?;
    // A call ID names the one result that the call left in this thread.
    if args.source_thread_id.is_none()
        && codex_tool_artifacts::command_log::parse_handle(&args.artifact_id).is_none()
        && let Some(id) = invocation.session.artifact_of_call(&args.artifact_id).await
    {
        args.artifact_id = id;
    }
    attempt.audit_only = args.audit_only;
    deliver_from_owner(invocation, attempt, args, /*redirected*/ false).await
}

/// The thread that was asked does not keep the artifact. Read it where the caller or one of its
/// workers does; the result names that thread for later pages.
async fn deliver_from_actual_owner(
    invocation: &ToolInvocation,
    attempt: &mut RecoveryAttemptObservation<'_>,
    mut args: ReadToolOutputArgs,
    missed: codex_protocol::ThreadId,
    redirected: bool,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    if !redirected && let Some(owner) = readable_owner(invocation, &args.artifact_id, missed).await {
        args.source_thread_id = (owner != invocation.session.thread_id).then_some(owner);
        return Box::pin(deliver_from_owner(invocation, attempt, args, /*redirected*/ true)).await;
    }
    Err(FunctionCallError::RespondToModel(
        missing_artifact_error(invocation, &args.artifact_id, missed).await,
    ))
}

async fn deliver_from_owner(
    invocation: &ToolInvocation,
    attempt: &mut RecoveryAttemptObservation<'_>,
    args: ReadToolOutputArgs,
    redirected: bool,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    let source_thread_id = args.source_thread_id.unwrap_or(invocation.session.thread_id);
    attempt.source_thread_id = source_thread_id;
    // Do not put arbitrary malformed argument text into diagnostic logs.
    if codex_tool_artifacts::command_log::parse_handle(&args.artifact_id).is_some() {
        attempt.artifact_id = args.artifact_id.clone();
    }
    attempt.phase = RecoveryPhase::Authorization;
    let foreign_source = authorize_owner(invocation, source_thread_id).await?;
    if args.audit_only {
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
        let selected = crate::tools::command_output_artifact::capture::read_command_log_with_origin(
            invocation.step_context.turn.config.codex_home.as_path(),
            &source_thread_id.to_string(), &args.artifact_id,
            &selectors, command_limit, search_wire_limit, Some(&invocation.cancellation_token),
        ).await;
        let Some((mut output, origin)) = (match selected {
            Ok(result) => result,
            Err(ReadToolOutputError::Expired) => {
                return deliver_from_actual_owner(invocation, attempt, args, source_thread_id, redirected).await;
            }
            Err(error) => return Err(FunctionCallError::RespondToModel(error.for_model())),
        }) else {
            if command_identity.is_some() {
                return Err(FunctionCallError::RespondToModel(COMMAND_LOG_DISAPPEARED.into()));
            }
            break;
        };
        if args.source_thread_id.is_some() { output["source_thread_id"] = serde_json::json!(source_thread_id); }
        let identity = (output["canonical_sha256"].clone(), output["canonical_bytes"].clone());
        if command_identity.as_ref().is_some_and(|previous| previous != &identity) {
            return Err(FunctionCallError::RespondToModel(COMMAND_LOG_CHANGED.into()));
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
                "availability_scope":COMMAND_CAPTURE_SCOPE,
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
                return Err(FunctionCallError::RespondToModel(COMMAND_RECOVERY_OVER_BUDGET.into()));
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
        // Command capture status does not authenticate the whole log. Keep
        // delivered spans as observations, not immutable-read inventory rows.
        let retained = output["retained_artifact_complete"] == true;
        let complete = success && retained && output["complete"] == true;
        let observed_ranges = retained
            .then(|| super::read_file::literal_read_ranges(&output, false)).flatten();
        let evidence = if let Some(ranges) = observed_ranges.as_ref().filter(|_| complete) {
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
                "identity":{"sha256":output["canonical_sha256"], "ranges":ranges, "values":values},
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
            .or_else(|| observed_ranges.as_ref().map(|ranges|
                serde_json::json!({"sha256":output["canonical_sha256"], "ranges":ranges})))
            .unwrap_or_default();
        attempt.phase = RecoveryPhase::CommandDelivery;
        let mut result = JsonToolOutput::with_success(output, Some(success))
            .with_code_mode_failure_as_data();
        if let Some(evidence) = evidence {
            result = result.with_sampling_request_signal(
                crate::tools::context::semantic_evidence_sampling_signal(evidence),
            );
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
            return deliver_from_actual_owner(invocation, attempt, args, source_thread_id, redirected).await;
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
        code_mode_recovery && snapshot.authenticity() == HistoricalAuthenticity::Authenticated,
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
        invocation.session.services.code_mode_service
            .raise_output_budget(cell_id, tokens);
    }
}
