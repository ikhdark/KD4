//! Dispatch one nested invocation through its existing tool owner. Keep
//! cancellation, evidence publication and terminal settlement in call order.

use std::sync::Arc;

use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::NestedCancellation;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use serde_json::Value as JsonValue;

use crate::FunctionCallError;
use crate::session::turn_execution::CodeModeToolResult;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::required_tool_error_terminal_cause;
use crate::tools::parallel::required_tool_terminal_cause;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;

use super::CodeModeNestedResultEvidence;
use super::ExecContext;
use super::PUBLIC_TOOL_NAME;
use super::command_control::nested_command_state;
use super::command_control::script_visible_nested_result;
use super::delivery::DeliveryObservation;
use super::delivery::cancelled_passive_delivery_wait;
use super::delivery::collected_delivery_streams;
use super::delivery_recovery;
use super::dispatch_input::build_nested_tool_payload;
use super::is_exec_tool_name;
use super::nested_results;
use super::nested_results::bounded_failed_nested_text;
use super::nested_results::nested_failure_delivery_identity;
use super::nested_results::nested_output_fingerprints;
use super::nested_results::retain_failed_dispatch_result;
use super::nested_results::retained_nested_output;
use super::operation_evidence;
use super::patch_review::patch_review_notice;

fn required_nested_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&JsonValue>,
) -> Option<RequiredToolTerminalCause> {
    required_tool_terminal_cause(outcome_context, signal)
}

pub(super) async fn call_nested_tool(
    exec: ExecContext,
    tool_runtime: ToolCallRuntime,
    invocation: CodeModeNestedToolCall,
    cancellation: NestedCancellation,
) -> Result<JsonValue, FunctionCallError> {
    let cancellation_token = cancellation.token().clone();
    let request_started_at = std::time::Instant::now();
    let CodeModeNestedToolCall {
        cell_id,
        parent_tool_call_id,
        runtime_tool_call_id,
        causal_predecessors,
        tool_name,
        tool_kind,
        input,
        nested_deadline,
        buffered_output_bytes: _,
    } = invocation;
    let nested_call_id = format!(
        "{PUBLIC_TOOL_NAME}-{}-{runtime_tool_call_id}",
        cell_id.as_str()
    );
    use codex_protocol::protocol::HookEventName;
    let no_dispatch_hooks = !exec.session.hooks().has_handler_for(HookEventName::PreToolUse)
        && !exec.session.hooks().has_handler_for(HookEventName::PostToolUse);
    let native_name = tool_runtime.native_name(&tool_name);
    let native_read_without_hooks =
        no_dispatch_hooks && matches!(native_name, Some("read_file" | "read_tool_output"));
    let recovery_arguments = (native_read_without_hooks && native_name == Some("read_tool_output"))
        .then_some(input.as_ref()).flatten();
    let (packet_ordinal, recovery_only) = exec
        .session
        .services
        .code_mode_service
        .admit_packet_call(
            &cell_id,
            nested_call_id
                .len()
                .saturating_add(tool_name.to_string().len())
                .saturating_add(parent_tool_call_id.as_ref().map_or(0, String::len))
                .saturating_add(cell_id.as_str().len())
                .saturating_add(runtime_tool_call_id.len()),
            recovery_arguments,
        )
        .map_err(|mut failure| {
            exec.report_failure(&tool_name.to_string(), &nested_call_id, cell_id.as_str(), &failure.message);
            if let Some(JsonValue::Object(details)) = failure.details.as_mut() {
                details.insert("call_id".to_string(), serde_json::json!(&nested_call_id));
                details.insert("cell_id".to_string(), serde_json::json!(cell_id.as_str()));
                details.insert("runtime_tool_call_id".to_string(), serde_json::json!(&runtime_tool_call_id));
            }
            FunctionCallError::structured(failure)
        })?;
    let dispatch_state = Arc::new(crate::tools::context::ToolDispatchState::new());
    let identity = operation_evidence::CallIdentity {
        exec: &exec,
        cell_id: &cell_id,
        call_id: &nested_call_id,
        parent_call_id: parent_tool_call_id.as_deref(),
        runtime_tool_call_id: &runtime_tool_call_id,
        tool_name: &tool_name,
        native_name,
    };
    exec.session
        .services
        .code_mode_service
        .record_packet_call_identity(
            identity,
            packet_ordinal,
            Arc::clone(&dispatch_state),
            native_read_without_hooks,
        );
    if is_exec_tool_name(&tool_name) {
        let message = format!("{PUBLIC_TOOL_NAME} cannot invoke itself");
        let failure = crate::tools::handlers::argument_refusal(message.clone(), "nested_recursion");
        if let Some(previous) = operation_evidence::publish_rejection(
            identity, tool_kind, None, failure.failure(), request_started_at.elapsed(), None,
        ) {
            tokio::select! {
                biased;
                _ = previous => {}
                _ = cancellation.token().cancelled() => {}
            }
        }
        exec.session
            .services
            .code_mode_service
            .complete_packet_call(
                &cell_id,
                packet_ordinal,
                true,
                Vec::new(),
                None,
                Some((RequiredToolTerminalCause::Failure, message.clone())),
            );
        return Err(failure);
    }
    // The first poll runs under the user-intent fence (invoke_with_user_intent)
    // so packet admission is ordered against steering. Payload construction and
    // cloning are proportional to the input and have no effects; run them after
    // the fence is released.
    // Handler entry re-checks the fence before any effect.
    tokio::task::yield_now().await;

    let payload = match build_nested_tool_payload(tool_kind, &tool_name, native_name, input) {
        Ok(payload) => payload,
        Err(error) => {
            let failure = crate::tools::handlers::argument_refusal(error.clone(), "nested_payload");
            exec.turn.turn_timing_state.record_native_nested_result(
                &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
                parent_tool_call_id.as_deref(), failure.model_message().len(),
            );
            let retention = retain_failed_dispatch_result(&exec, &cell_id, packet_ordinal, &nested_call_id,
                &tool_name, Arc::new(serde_json::json!({"tool_failure":failure.failure(),
                    "payload_authority":"requested"})), &error);
            if let Some(previous) = operation_evidence::publish_rejection(
                identity, tool_kind, None, failure.failure(), request_started_at.elapsed(), retention.map(|retention| retention.work),
            ) {
                tokio::select! {
                    biased;
                    _ = previous => {}
                    _ = cancellation.token().cancelled() => {}
                }
            }
            let (retained_output, output_truncated, _) = bounded_failed_nested_text(&error);
            tool_runtime
                .record_code_mode_failure(
                    (cell_id.as_str(), &nested_call_id, false),
                    &tool_name,
                    None,
                    None,
                    &error,
                    None,
                )
                .await;
            exec.session
                .services
                .code_mode_service
                .complete_packet_call(
                    &cell_id,
                    packet_ordinal,
                    true,
                    Vec::new(),
                    Some(CodeModeNestedResultEvidence {
                        failed: true,
                        patch_advisory: None,
                        command_state: None,
                        output_fingerprints: Vec::new(),
                        printed_read_projection: None,
                        failure_identity: None,
                        delivery_observation: None,
                        ordinal: packet_ordinal,
                        call_id: nested_call_id,
                        parent_call_id: parent_tool_call_id,
                        parent_cell_id: cell_id.to_string(),
                        runtime_tool_call_id,
                        tool_name: tool_name.to_string(),
                        output: retained_output,
                        output_truncated,
                    }),
                    None,
                );
            return Err(failure);
        }
    };
    exec.turn.turn_timing_state.record_nested_dependencies(cell_id.as_str(),
        &runtime_tool_call_id, parent_tool_call_id.as_deref(), causal_predecessors);
    let call = ToolCall {
        tool_name: tool_name.clone(),
        call_id: nested_call_id.clone(),
        payload: payload.clone(),
    };
    // Keep result/evidence adapters on the selected original owner too.
    // Malformed groups still enter the normal failure/packet-settlement path.
    let resolved = tool_runtime.resolve_tool_call(call.clone());
    let owner = resolved.as_ref().map(|resolved| resolved.call()).unwrap_or(&call);
    let tool_name = owner.tool_name.clone();
    let native_name = tool_runtime.native_name(&tool_name);
    let native_read = matches!(native_name, Some("read_file" | "read_tool_output"));
    let native_command = matches!(native_name, Some("exec_command" | "cargo_workspace" | "write_stdin"));
    let identity = operation_evidence::CallIdentity { tool_name: &tool_name, native_name, ..identity };
    let payload = owner.payload.clone();
    let native_read_without_hooks = native_read_without_hooks && native_read;
    // Filled by dispatch only after workspace admission, including any edits
    // that finish while this nested call waits for its lease.
    let admitted_revision = Arc::new(std::sync::Mutex::new(None));

    let dispatch_started_at = std::time::Instant::now();
    let result = tool_runtime
        .clone()
        .handle_tool_call_with_admitted_revision(
            call,
            resolved,
            ToolCallSource::CodeMode {
                cell_id: cell_id.to_string(),
                parent_call_id: parent_tool_call_id.clone(),
                runtime_tool_call_id: runtime_tool_call_id.clone(),
                nested_deadline,
                // Whoever stops this call records why before signalling; the
                // aborted-result formatter reads it rather than assuming the
                // user interrupted.
                cancellation_cause: Some(cancellation.cause_cell()),
            },
            cancellation_token,
            Some(Arc::clone(&admitted_revision)),
            None,
            Arc::clone(&dispatch_state),
        )
        .await;
    let mut result = match result {
        Ok(result) => result,
        Err(error) => {
            use codex_protocol::tool_failure::{ToolEffectsState, ToolExecutionState};
            let owner_failure = error.failure();
            let settled_without_effects = no_dispatch_hooks
                && owner_failure.live_operations.is_empty()
                && ((native_read_without_hooks && owner_failure.effects != ToolEffectsState::Reported)
                    || (owner_failure.effects == ToolEffectsState::None
                        && matches!(owner_failure.execution_state, ToolExecutionState::Completed | ToolExecutionState::NotStarted)));
            let message = owner_failure.model_message();
            // The error channel uses this serialized failure envelope, not
            // the recovery-only result with its payload-authority metadata.
            exec.turn.turn_timing_state.record_native_nested_result(
                &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
                parent_tool_call_id.as_deref(), message.len(),
            );
            // No post-hook payload was returned on this path. Name the
            // attempted payload as such instead of asserting it executed.
            let failure_result = serde_json::json!({
                "tool_failure": owner_failure, "payload_authority": "requested",
            });
            let failure_result = Arc::new(failure_result);
            let (retention, exact, transport_receipt) = retain_failed_dispatch_result(
                &exec, &cell_id, packet_ordinal, &nested_call_id,
                &tool_name, Arc::clone(&failure_result), &message,
            ).map_or((None, None, None), |retention| {
                (Some(retention.work), retention.exact, retention.transport_receipt)
            });
            let previous = operation_evidence::publish(
                identity,
                &payload,
                failure_result,
                true,
                dispatch_started_at.elapsed(),
                exact,
                retention,
            );
            if let Some(previous) = previous {
                tokio::select! {
                    biased;
                    _ = previous => {}
                    _ = cancellation.token().cancelled() => {}
                }
            }
            let (retained_output, output_truncated, _) = bounded_failed_nested_text(&message);
            let failure_identity = nested_failure_delivery_identity(&error, message.len());
            let terminal_cause = required_tool_error_terminal_cause(&error);
            // The attempted payload is authoritative when no pre-tool hook
            // could replace it. Retain that action for repeated-failure
            // detection; hook-rewritten failures still have unknown arguments.
            let failure_payload = (!exec.session.hooks().has_handler_for(
                codex_protocol::protocol::HookEventName::PreToolUse,
            )).then_some(&payload);
            let delivery_observation = (no_dispatch_hooks && native_name == Some("write_stdin"))
                .then(|| cancelled_passive_delivery_wait(&tool_name, &payload, &owner_failure))
                .flatten();
            tool_runtime
                .record_code_mode_failure(
                    (cell_id.as_str(), &nested_call_id, delivery_observation.is_some()),
                    &tool_name,
                    failure_payload,
                    dispatch_state.error_settlement(),
                    &message,
                    Some(&owner_failure),
                )
                .await;
            exec.session
                .services
                .code_mode_service
                .complete_packet_call(
                    &cell_id,
                    packet_ordinal,
                    settled_without_effects,
                    Vec::new(),
                    Some(CodeModeNestedResultEvidence {
                        failed: true,
                        patch_advisory: None,
                        command_state: None,
                        output_fingerprints: Vec::new(),
                        printed_read_projection: None,
                        failure_identity,
                        delivery_observation,
                        ordinal: packet_ordinal,
                        call_id: nested_call_id,
                        parent_call_id: parent_tool_call_id,
                        parent_cell_id: cell_id.to_string(),
                        runtime_tool_call_id,
                        tool_name: tool_name.to_string(),
                        output: retained_output,
                        output_truncated,
                    }),
                    terminal_cause.map(|cause| (cause, message)),
                );
            if let Some(receipt) = transport_receipt {
                let mut failure = owner_failure;
                failure.details = Some(receipt);
                return Err(FunctionCallError::structured(failure));
            }
            return Err(error);
        }
    };
    // Dispatch applies pre-tool hooks. All settled evidence must describe the
    // invocation the owner actually executed, not the pre-hook request.
    // Draft hunk ordinals belong to the submitted string, not to a
    // replacement supplied by a pre-tool hook.
    let patch_input_unchanged = native_name == Some("apply_patch")
        && matches!(&payload, crate::tools::context::ToolPayload::Custom { .. })
        && payload == result.payload;
    let payload = result.payload.clone();
    let outcome_context = result.outcome_context();
    let mut signal = result.sampling_request_signal();
    if let Some(revision) = *admitted_revision
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        signal.get_or_insert_with(|| serde_json::json!({}))["validation_mutation_revision"] =
            serde_json::json!(revision);
    }
    let canonical_artifact_required = result.requires_canonical_artifact();
    let retained_artifact = result.canonical_delivery_artifact();
    let delivery_artifact = canonical_artifact_required
        .then(|| retained_artifact.clone())
        .flatten();
    let receipts = result.intrinsic_deterministic_continuation_receipts();
    let source_dependencies = result.source_dependencies.clone();
    if let Some(continuation) = result.owner_drained_continuation() {
        exec.turn
            .turn_timing_state
            .record_owner_drained_continuation();
        exec.session
            .services
            .code_mode_service
            .record_owner_drained_continuation(&cell_id, continuation);
    }
    let post_tool_use_feedback = result.take_code_mode_feedback();
    let failure_is_error = result.code_mode_failure_is_error();
    // Aborted reads may still carry an unresolved handler settlement. That is
    // missing evidence, not an unfinished external effect.
    let native_read_without_effects = native_read_without_hooks
        && result.result.tool_failure().is_none_or(|failure| {
            failure.live_operations.is_empty()
                && failure.effects != codex_protocol::tool_failure::ToolEffectsState::Reported
        });
    // Earlier prints must not erase a later command's JavaScript result. The
    // outer projection bounds and retains the combined printed output; shrinking
    // the tool result here can discard small, unspilled output before it reaches
    // that boundary. Keep the cell-sized per-result cap and envelope reserve.
    let budget = exec
        .session
        .services
        .code_mode_service
        .output_budget(cell_id.as_str())
        .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        * 4
        / 5;

    // Wrapper cancellation is an ordinary response carrying the same
    // native live-operation identity as the structured error path.
    let cancelled_wait = (no_dispatch_hooks && native_name == Some("write_stdin"))
        .then(|| result.result.tool_failure()).flatten()
        .and_then(|failure| cancelled_passive_delivery_wait(&tool_name, &payload, &failure));
    let (result_value, operation_history) = result.code_mode_result_with_budget(budget);
    tracing::info!(event.name = "codex.code_mode_nested_tool.semantic_result",
        turn_id = %exec.turn.sub_id, runtime_cell_id = %cell_id,
        runtime_tool_call_id = %runtime_tool_call_id,
        parent_tool_call_id = ?parent_tool_call_id,
        tool_name = %tool_name,
        semantic_outcome = ?outcome_context.outcome,
        exit_code = result_value.get("exit_code").and_then(JsonValue::as_i64),
        "owning tool classified nested result independently of transport completion");
    let scoped_artifact_recovery = native_read_without_effects
        && outcome_context.outcome == ToolOutputOutcome::Failure
        && !recovery_only
        && !failure_is_error
        && !cancellation.token().is_cancelled()
        && native_name == Some("read_tool_output")
        && delivery_recovery::recoverable_command_log_byte_omissions(&result_value).is_some();
    let recovery = exec
        .session
        .services
        .code_mode_service
        .record_delivery_evidence(
            &cell_id,
            native_name,
            (canonical_artifact_required, delivery_artifact),
            signal.as_ref(),
            &result_value,
            recovery_only,
        );
    let nested_results::script::NestedScriptPacket {
        result_value,
        producer_result,
        nested_failed,
        retained_output,
        output_truncated,
        result_bytes,
    } = nested_results::script::prepare_packet(
        &exec.turn.turn_timing_state,
        &tool_name,
        native_name,
        result_value,
        operation_history,
        recovery,
        outcome_context.outcome,
    );
    exec.turn.turn_timing_state.record_native_nested_result(
        &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
        parent_tool_call_id.as_deref(), result_bytes,
    );
    // Source evidence may outlive the packet; retain its independent pin when
    // it cannot use a compact native read receipt or a small inline observation.
    let compact_source_read =
        native_name == Some("read_file") && result_value["source_sha256"].is_string();
    let needs_source_pin = parent_tool_call_id.is_some()
        && source_dependencies
            .as_ref()
            .is_some_and(|dependencies| !dependencies.is_empty())
        && result_bytes > 4_096
        && !compact_source_read;
    let oversized = result_bytes > nested_results::MAX_INLINE_RUNTIME_RESULT_BYTES;
    // Oversized failures need the original structured envelope, not a
    // producer artifact that may contain only stdout or a different view.
    let mut recovery_artifact = retained_artifact.filter(|_| !(nested_failed && oversized));
    let inline_recovery = recovery_artifact.is_none() && !needs_source_pin
        && exec.session.services.code_mode_service.try_record_inline_packet_recovery(
            &cell_id, packet_ordinal, result_bytes, || serde_json::json!({
                "call_id":nested_call_id, "tool_name":tool_name.to_string(),
                "native_artifact_read":native_read_without_hooks,
                "failed":!matches!(outcome_context.outcome, ToolOutputOutcome::Success | ToolOutputOutcome::Yielded),
                "outcome":{"result":result_value},
            }),
        );
    let defer_retention = recovery_artifact.is_none() && !inline_recovery;
    // Publish the capability before handing storage to an independent owner.
    // It remains usable after the runtime cell and packet state are retired.
    let retention_id = defer_retention.then(crate::tools::command_output_artifact::ToolOutputArtifactId::new);
    // Only the exact post-wrapper JSON persisted by this call may be shared
    // with the operation archive. Producer artifacts may contain a different
    // projection or raw stdout despite being valid script recovery sources.
    let exact_operation_result: Option<operation_evidence::ExactResultArtifact> =
        (defer_retention && result_bytes >= operation_evidence::MAX_INLINE_RECEIPT_BYTES)
            .then(|| Arc::new(std::sync::OnceLock::new()));
    let retention_owner = retention_id.map(|id| {
        crate::tools::command_output_artifact::reserve_canonical_retention(
            &exec.turn.config.codex_home, &exec.session.thread_id.to_string(), id,
        )
    });
    // Reserve a transport-safe representation before the remote bridge tries
    // encoding. Raw result bytes remain canonical; transport never reruns the
    // producer or converts its completed success into a frame-size failure.
    let large_result_receipt = oversized.then(|| {
        let artifact = recovery_artifact.as_ref().map(|(id, sha256, bytes)| serde_json::json!({
            "artifact_id":id, "canonical_sha256":sha256,"canonical_bytes":bytes,
            "canonical_retention":"complete",
            "recovery":{"tool":"read_tool_output","arguments":{"artifact_id":id,
                "selectors":[{"kind":"bytes","start":0,"end":bytes}]}}
        })).unwrap_or_else(|| serde_json::json!({
            "artifact_id":retention_id.map(|id| id.to_string()), "canonical_bytes":result_bytes,
            "canonical_retention":"pending", "retry_safe":false,
            "recovery":{"tool":"read_tool_output","arguments":{"artifact_id":retention_id.map(|id| id.to_string()),
                "selectors":[{"kind":"bytes","start":0,"end":result_bytes}]}}
        }));
        serde_json::json!({"result_retained":true,"call_id":nested_call_id,
            "completed":outcome_context.outcome == ToolOutputOutcome::Success,
            "failed":nested_failed, "outcome":artifact,
            "notice":"The raw result is retained, not inline. Recover it with bounded read_tool_output selections; do not replay the tool."})
    });
    if let Some(id) = retention_id {
        exec.session.services.code_mode_service.record_packet_recovery(&cell_id, packet_ordinal,
            serde_json::json!({"call_id":nested_call_id,"tool_name":tool_name.to_string(),
                "outcome":{"artifact_id":id.to_string(),"canonical_retention":"pending",
                    "retry_safe":false,"recovery":{"tool":"read_tool_output","arguments":{
                        "artifact_id":id.to_string(),"selectors":[{"kind":"bytes","start":0,"end":result_bytes}]}}}}));
    }
    let has_source_dependencies = source_dependencies
        .as_ref()
        .is_some_and(|dependencies| !dependencies.is_empty());
    let result_value = Arc::new(result_value);
    let retention = (!inline_recovery || (parent_tool_call_id.is_some() && has_source_dependencies)).then(|| {
        let exec = exec.clone();
        let cell_id = cell_id.clone();
        let nested_call_id = nested_call_id.clone();
        let parent_tool_call_id = parent_tool_call_id.clone();
        let tool_name = tool_name.clone();
        let result_value = result_value.clone();
        let retained_output = retained_output.clone();
        let exact_operation_result = exact_operation_result.clone();
        let failed = !matches!(
            outcome_context.outcome,
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
        );
        async move {
            if let Some(id) = retention_id {
                let canonical = codex_tools::CanonicalToolResult::json_bytes(&result_value);
                let artifact =
                    crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
                        &exec.turn.config.codex_home,
                        &exec.session.thread_id.to_string(),
                        &canonical,
                        id,
                    )
                    .await;
                if let Some(owner) = retention_owner {
                    owner.settle(&artifact);
                }
                if artifact.complete
                    && let Some(id) = artifact.artifact_id()
                {
                    exec.session
                        .register_tool_artifact_origin(
                            id.clone(),
                            nested_call_id.clone(),
                            canonical.exact_bytes,
                            canonical.sha256.clone(),
                        )
                        .await;
                    let exact = (id, canonical.sha256, canonical.exact_bytes);
                    if let Some(slot) = exact_operation_result {
                        let _ = slot.set(exact.clone());
                    }
                    recovery_artifact = Some(exact);
                }
            }
            if !inline_recovery {
                let recovery = if let Some((id, sha256, bytes)) = &recovery_artifact {
                    serde_json::json!({
                        "artifact_id": id, "canonical_sha256": sha256, "canonical_bytes": bytes,
                        "recovery": {"tool":"read_tool_output", "arguments": {
                            "artifact_id":id, "selectors":[{"kind":"bytes","start":0,"end":bytes}]
                        }},
                    })
                } else {
                    nested_results::retention_failure(&retained_output, output_truncated)
                };
                let settlement = serde_json::json!({"call_id":nested_call_id,"tool_name":tool_name.to_string(),
                        "failed":failed,
                        "outcome":recovery});
                nested_results::settle_packet_recovery(&exec, &cell_id, packet_ordinal, settlement).await;
            }
            if let Some(parent_call_id) = parent_tool_call_id.as_ref()
                && has_source_dependencies
            {
                let evidence_output = if result_bytes <= 4_096 {
                    Some(result_value.to_string())
                } else if compact_source_read {
                    Some(crate::tool_history::compact_read_evidence(&result_value).to_string())
                } else {
                    recovery_artifact.as_ref().map(|(id, _, bytes)| serde_json::json!({
                        "artifact_id":id, "historical_source":true, "recovery_tool":"read_tool_output",
                        "selectors":[{"kind":"bytes","start":0,"end":bytes}],
                    }).to_string())
                };
                if let Some(output) = evidence_output {
                    exec.session
                        .register_code_mode_nested_evidence(
                            parent_call_id.clone(),
                            nested_call_id.clone(),
                            output,
                        )
                        .await;
                }
            }
        }
    });
    let preceding = if defer_retention {
        retention.map(futures::FutureExt::boxed)
    } else {
        if let Some(retention) = retention {
            retention.await;
        }
        None
    };
    let previous_publication = operation_evidence::publish(
        identity,
        &payload,
        Arc::clone(&result_value),
        nested_failed,
        dispatch_started_at.elapsed(),
        exact_operation_result,
        preceding,
    );
    if let Some(previous) = previous_publication {
        tokio::select! {
            biased;
            _ = previous => {}
            _ = cancellation.token().cancelled() => {}
        }
    }
    let mut script_result = large_result_receipt.unwrap_or_else(|| {
        let value = result_value.as_ref().clone();
        if native_command {
            script_visible_nested_result(value, &nested_call_id, packet_ordinal)
        } else {
            value
        }
    });
    if patch_input_unchanged
        && script_result["outcome"] == "failed"
        && script_result["historical_receipt"] != true
        && script_result["manifest"].is_array()
    {
        script_result["patch_input_unchanged"] = JsonValue::Bool(true);
    }
    let (retained_output, preview_truncated, overflow_controls) =
        retained_nested_output(native_command, &result_value, retained_output);
    let cancelled_wait = cancelled_wait.filter(|_| nested_failed);
    let nested_result = CodeModeNestedResultEvidence {
        patch_advisory: (native_name == Some("apply_patch"))
            .then(|| patch_review_notice(&result_value))
            .flatten(),
        failed: !matches!(
            outcome_context.outcome,
            codex_tools::ToolOutputOutcome::Success | codex_tools::ToolOutputOutcome::Yielded
        ),
        command_state: nested_command_state(
            native_command.then_some(&tool_name),
            &nested_call_id,
            &payload,
            &result_value,
        ),
        output_fingerprints: nested_output_fingerprints(native_command, &result_value),
        printed_read_projection: (!nested_failed
            && native_read
            && script_result["results"].as_array().is_some_and(|rows| rows.iter().any(|row|
                row["selector"]["kind"] == "section" && row["selector"]["id"] == "outline")))
            .then(|| codex_code_mode::printed_tool_result(&tool_name, &script_result))
            .flatten()
            .map(|projection| projection.to_string()),
        failure_identity: None,
        delivery_observation: if cancelled_wait.is_some() {
            cancelled_wait
        } else if scoped_artifact_recovery && !cancellation.token().is_cancelled() {
            Some(DeliveryObservation::ScopedArtifactRecovery)
        } else {
            (no_dispatch_hooks && native_name == Some("write_stdin")
                && !nested_failed && !cancellation.token().is_cancelled())
                .then(|| collected_delivery_streams(&tool_name, &payload, &script_result))
                .flatten()
        },
        ordinal: packet_ordinal,
        call_id: nested_call_id.clone(),
        parent_call_id: parent_tool_call_id,
        parent_cell_id: cell_id.to_string(),
        runtime_tool_call_id,
        tool_name: tool_name.to_string(),
        output: retained_output,
        output_truncated: output_truncated || preview_truncated,
    };
    let scoped_artifact_recovery = nested_result.delivery_observation
        == Some(DeliveryObservation::ScopedArtifactRecovery);
    let post_context_failure = signal
        .as_ref()
        .and_then(|signal| signal.get("post_tool_context_error").or_else(|| signal.get("required_accounting_error")))
        .and_then(JsonValue::as_str)
        .map(|message| (RequiredToolTerminalCause::Failure, message.to_string()));
    if let Some((_, message)) = &post_context_failure {
        exec.report_failure(&tool_name.to_string(), &nested_call_id, cell_id.as_str(), message);
    }
    let required_terminal = post_context_failure.or_else(|| {
        required_nested_tool_terminal_cause(outcome_context, signal.as_ref())
            .filter(|cause| failure_is_error || matches!(cause, RequiredToolTerminalCause::Blocked))
            .map(|cause| {
                let label = match cause {
                    RequiredToolTerminalCause::Blocked => "blocked",
                    RequiredToolTerminalCause::Failure => "failed",
                };
                (
                    cause,
                    format!("required nested tool `{}` {label}", tool_name.name),
                )
            })
    });
    if cancellation.token().is_cancelled() {
        // The script's wait for this call ended first (wrapper deadline, cell
        // end or termination), so it observed only an error. Keep the owner's
        // settled outcome model-visible even when the script completes.
        let mut settlement = serde_json::json!({"unobserved_nested_settlement": {
            "call_id": nested_result.call_id,
            "tool_name": nested_result.tool_name,
            "failed": nested_result.failed,
            "output": nested_result.output,
            "output_truncated": nested_result.output_truncated,
            "retry_safe": false,
            "notice": "The script's wait for this call was cancelled, so it saw only an error. This is the owner's settled outcome: inspect it before retrying, and do not replay effects it reports.",
        }});
        if let Some(controls) = overflow_controls {
            settlement["unobserved_nested_settlement"]["controls"] = controls;
        }
        exec.session
            .services
            .code_mode_service
            .record_unobserved_settlement(&cell_id, settlement);
    }
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            &cell_id,
            packet_ordinal,
            native_read_without_effects,
            post_tool_use_feedback,
            Some(nested_result),
            required_terminal,
        );

    tool_runtime.record_code_mode_result(
        &nested_call_id,
        CodeModeToolResult {
            cell_id: cell_id.as_str(),
            tool_name: &tool_name,
            payload: &payload,
            source_dependencies,
            outcome_context,
            signal: signal.as_ref(),
            result: producer_result.as_ref().unwrap_or(&result_value),
            settlement: dispatch_state.result_settlement(),
            canonical_artifact_required,
            scoped_artifact_recovery,
            scoped_wait_recovery: cancelled_wait.is_some(),
        },
        &receipts,
    );

    nested_results::script::deliver_result(
        &tool_name,
        outcome_context.outcome,
        failure_is_error,
        oversized,
        &result_value,
        script_result,
    )
}
