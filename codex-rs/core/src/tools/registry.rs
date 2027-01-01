//! Dispatch registered tools through validation, hooks, execution and output settlement.

mod catalog;
mod hooks;

pub(crate) use catalog::RegisteredTool;
use catalog::tool_not_registered_failure;
use catalog::unsupported_tool_call_message;

mod feedback;
mod output_projection;
mod preflight;
pub(crate) use preflight::{rejection_message, schema_compile_error};
mod result;
pub(super) mod runtime;
mod schema_diagnostics;
mod handler_entry;
mod invocation_identity;
mod phase_timing;
mod provider_read_offer;
mod output_measurement;
mod cancelled_result;
mod unavailable_delivery;
mod host_notice;
mod payload_refusal;
mod post_tool_hook;
mod projection_delivery;
mod retry_gate;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::client_common::ToolSchemaArtifact;
use crate::hook_runtime::record_additional_contexts;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::flat_tool_name;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::with_parsed_function_arguments;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use feedback::deliver_post_tool_use_outcome;
use payload_refusal::check_payload;
use payload_refusal::explain_handler_rejection;
use post_tool_hook::run_post_tool_hook;
use projection_delivery::deliver_model_projection;
use provider_read_offer::settle_offer_eligibility;
use retry_gate::admit_retry;
pub(crate) use crate::tools::registry::unavailable_delivery::model_delivery_unavailable_receipt;
pub(crate) use output_projection::precomputed_projection_source_dependencies;
use output_projection::projection_is_provider_visible;
pub(crate) use output_projection::with_precomputed_projection_source_dependencies;
pub(crate) use output_projection::ModelToolProjection;
pub(crate) use crate::tools::registry::cancelled_result::install_synthetic_terminal_projection;
pub(crate) use crate::tools::registry::provider_read_offer::ProviderReadOffer;
pub(crate) use crate::tools::registry::cancelled_result::record_synthetic_terminal_attempt;
pub(crate) use crate::tools::registry::output_measurement::record_tool_result_measurement;
pub(crate) use runtime::CoreToolRuntime;
pub(crate) use runtime::NativeOperationRoute;
pub(crate) use runtime::PostToolUsePayload;
pub(crate) use runtime::PreToolUsePayload;
pub(crate) use runtime::TerminalFailureReuse;
pub(crate) use runtime::ToolCleanupPolicy;
pub(crate) use runtime::ToolExecutionTiming;
pub(crate) use runtime::ToolSemanticCapabilities;
pub(crate) use runtime::ToolTelemetryTags;
pub(crate) use runtime::rewritten_arguments_not_serialized;
pub(crate) use schema_diagnostics::argument_schema_diagnostic;
pub(crate) use schema_diagnostics::bounded_preflight_diagnostic;

pub use codex_tools::ToolExecutor;
pub use codex_tools::ToolExposure;

pub(crate) use crate::tool_history::UNAVAILABLE_MODEL_PROJECTION;
pub(crate) use invocation_identity::authorized_tool_invocation_sha256;
pub(crate) use invocation_identity::canonical_tool_invocation_value;
pub(crate) use result::AnyToolResult;
pub(super) use catalog::ToolUnavailableReason;
use handler_entry::handle_any_tool;
use phase_timing::LifecyclePhase;
use phase_timing::record_lifecycle_phase;

// Child modules log under this module's path, so existing log filters keep matching.
pub(super) const LOG_TARGET: &str = module_path!();

pub struct ToolRegistry {
    tools: HashMap<ToolName, RegisteredTool>,
    model_visible_schemas: Arc<ToolSchemaArtifact>,
}

impl ToolRegistry {
    /// The router authorizes the final, prepared invocation. Never expand or run hooks again here.
    pub(crate) async fn dispatch_any_with_terminal_outcome(
        &self,
        invocation: ToolInvocation,
        hook_input_notice: Option<String>,
        dispatch_state: Arc<ToolDispatchState>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let mut attempt = self.capture_operation_attempt(&invocation, &dispatch_state).await;
        let mut result = self.dispatch_with_operation_attempt(
            invocation.clone(), hook_input_notice, Arc::clone(&dispatch_state), &mut attempt,
        ).await;
        if !dispatch_state.handler_started()
            && let Err(error @ FunctionCallError::RespondToModel(_)) = &mut result
        {
            // Only a hook, admission or cancellation spoke. What the input asks for did not start.
            *error = crate::tools::handlers::call_not_started(error.to_string());
        }
        // This is a reused recovery receipt, not a new execution/failure. Do
        // not overwrite the unresolved owner attempt with the preflight refusal.
        if attempt.recovery_deferred {
            return result;
        }
        let owner_failure = match &result {
            Ok(output) => output.result.tool_failure(),
            Err(error) => Some(error.failure()),
        };
        if dispatch_state.cancelled_nested_attempt(invocation.source.cancellation_cause()).is_some() {
            use codex_protocol::tool_failure::{ToolEffectsState, ToolExecutionState};
            let known_settlement = result.as_ref().is_ok_and(AnyToolResult::success_for_logging)
                || owner_failure.as_ref().is_some_and(|failure| {
                    failure.execution_state == ToolExecutionState::Completed
                        && failure.effects != ToolEffectsState::Unknown
                });
            if !known_settlement {
                // The cancellation owner joins cleanup and records the exact
                // timeout before admitting another exclusive dispatch.
                return result;
            }
        }
        if !dispatch_state.handler_started() {
            // A failed hook, cancellation or admission did not execute the
            // operation described by the tool input. Keep its diagnostics,
            // not an effect fence on the handler that never ran.
            attempt.mark_handler_not_started();
        }
        crate::tools::operation_history::settle(&mut attempt, &result);
        let advisory = invocation.session.record_operation_attempt(attempt).await;
        match &mut result {
            Ok(output) => {
                // A success needs no memory of the failures before it.
                if output.outcome_for_logging() != ToolOutputOutcome::Success {
                    output.operation_history = Some(advisory.clone());
                }
            }
            Err(FunctionCallError::Structured(failure)) => {
                crate::tools::operation_history::annotate_failure(failure, &advisory);
            }
            Err(error @ FunctionCallError::RespondToModel(_)) => {
                let mut failure = error.failure();
                crate::tools::operation_history::annotate_failure(&mut failure, &advisory);
                *error = FunctionCallError::structured(failure);
            }
            // Preserve terminal/refusal variants and their existing control flow.
            Err(_) => {}
        }
        dispatch_state.record_settlement(advisory, owner_failure, result.is_err());
        result
    }

    async fn capture_operation_attempt(
        &self, invocation: &ToolInvocation, dispatch_state: &ToolDispatchState,
    ) -> crate::tools::operation_history::OperationAttempt {
        let registered = self.tools.get(&invocation.tool_name);
        let mut attempt = crate::tools::operation_history::capture(
            invocation, registered.map(RegisteredTool::effective_contract_revision),
            registered.and_then(RegisteredTool::provider_authority),
        ).await;
        if dispatch_state.access().repeatable() {
            attempt.mark_observation_only();
        }
        if registered.is_some_and(|tool| {
            tool.authorization_class() == TypedToolClass::RootTaskControl
                && tool.runtime().semantic_tool_name() == ToolName::plain("spawn_agent")
        }) {
            attempt.mark_native_spawn();
        }
        attempt
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "tool dispatch must keep active-turn accounting atomic"
    )]
    async fn dispatch_with_operation_attempt(
        &self,
        invocation: ToolInvocation,
        hook_input_notice: Option<String>,
        dispatch_state: Arc<ToolDispatchState>,
        attempt: &mut crate::tools::operation_history::OperationAttempt,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let tool_name = invocation.tool_name.clone();
        let parsed_function_arguments =
            ParsedFunctionArguments::from_payload(&invocation.payload);
        let tool_name_flat = flat_tool_name(&tool_name);
        let call_id_owned = invocation.call_id.clone();
        let otel = invocation.step_context.turn.session_telemetry.clone();
        let base_tool_result_tags = [
            ("sandbox", "none"),
            ("sandbox_policy", "danger-full-access"),
        ];

        {
            let mut active = invocation.session.active_turn.lock().await;
            if let Some(active_turn) = active.as_mut() {
                let mut turn_state = active_turn.turn_state.lock().await;
                turn_state.tool_calls = turn_state.tool_calls.saturating_add(1);
            }
        }
        let log_rejection = |message: &str, tags: &[(&str, &str)], fields: &[(&str, &str)]| {
            let log_payload = invocation.payload.log_payload();
            otel.tool_rejection_with_tags(
                tool_name_flat.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                message,
                tags,
                fields,
            );
        };
        let Some(registered) = self.tools.get(&tool_name) else {
            let message = unsupported_tool_call_message(&invocation.payload, &tool_name, &self.tools);
            log_rejection(&message, &base_tool_result_tags, &[]);
            let err = tool_not_registered_failure(
                message,
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
            );
            dispatch_state.try_complete();
            return Err(err);
        };
        let tool = Arc::clone(registered.runtime());
        let external_tool = registered.authorization_class() == TypedToolClass::DynamicExternal;
        // Also for a call that is then refused: its guide helps with the next one.
        crate::session::topic_guides::note_tool(&invocation.step_context.turn, &tool.semantic_tool_name());

        let telemetry_tags = tool.telemetry_tags(&invocation).await;
        let mut tool_result_tags =
            Vec::with_capacity(base_tool_result_tags.len() + telemetry_tags.len());
        let mut extra_trace_fields = Vec::new();
        tool_result_tags.extend_from_slice(&base_tool_result_tags);
        for (key, value) in &telemetry_tags {
            if *key == "mcp_server" {
                extra_trace_fields.push((*key, value.as_str()));
            } else {
                tool_result_tags.push((*key, value.as_str()));
            }
        }
        let validate_arguments =
            external_tool || matches!(invocation.source, ToolCallSource::CodeMode { .. });
        if let Err(failure) = check_payload(
            registered,
            &invocation,
            parsed_function_arguments.as_ref(),
            validate_arguments,
        ) {
            let message = failure.to_string();
            log_rejection(&message, &tool_result_tags, &extra_trace_fields);
            let err = FunctionCallError::structured(failure);
            dispatch_state.try_complete();
            return Err(err);
        }

        // Counts the calls whose payload was accepted.
        record_lifecycle_phase(&invocation, LifecyclePhase::NotifyStart, Instant::now());

        let hook_rewrote_input = hook_input_notice.is_some();
        if hook_rewrote_input {
            // The workspace may have moved since the first capture.
            *attempt = self.capture_operation_attempt(&invocation, &dispatch_state).await;
        }
        // Recorded after PreToolUse hooks so a hook sees only earlier dispatches.
        invocation
            .step_context
            .turn
            .record_dispatched_tool_name(tool_name_flat.as_ref());

        if let Some(notice) = hook_input_notice
            && let Err(error) = record_additional_contexts(
                &invocation.session,
                &invocation.step_context.turn,
                vec![notice],
            )
            .await
        {
            let error =
                FunctionCallError::Fatal(format!("Could not record hook input context: {error}"));
            dispatch_state.try_complete();
            return Err(error);
        }

        // Prepared calls may have waited for workspace admission while another
        // tool's post hook stopped the turn. Do not enter their handler now.
        if let Err(error) = hooks::check_post_tool_stop(&invocation) {
            dispatch_state.try_complete();
            return Err(error);
        }

        admit_retry(&invocation, attempt, &dispatch_state).await?;

        let invocation_for_tool = invocation.clone();
        let handler_dispatch_state = Arc::clone(&dispatch_state);
        let handler_attempt = &*attempt;
        let log_payload = invocation.payload.log_payload();

        let phase_started = Instant::now();
        let mut result = otel
            .log_tool_result_with_tags(
                tool_name_flat.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                &tool_result_tags,
                &extra_trace_fields,
                || {
                    let tool = tool.clone();
                    let parsed_function_arguments = parsed_function_arguments.clone();
                    let payload = &invocation.payload;
                    async move {
                        let result = with_parsed_function_arguments(
                            parsed_function_arguments.clone(),
                            handle_any_tool(tool.as_ref(), invocation_for_tool, handler_dispatch_state.as_ref(), handler_attempt),
                        )
                        .await;
                        result.map_err(|error| {
                            explain_handler_rejection(
                                error,
                                registered,
                                payload,
                                parsed_function_arguments.as_ref(),
                                validate_arguments,
                            )
                        })
                    }
                },
                AnyToolResult::success_for_logging,
                |result| {
                    result.result.log_output_stats()
                        .map(codex_otel::ToolResultOutputStats::from)
                        .unwrap_or_else(|| result.result.log_preview().into())
                },
            )
            .await;
        record_lifecycle_phase(&invocation, LifecyclePhase::Handler, phase_started);
        if !external_tool
            && tool_name == ToolName::plain("write_stdin")
            && tool.semantic_tool_name() == ToolName::plain("write_stdin")
            && let Ok(output) = &result
        {
            crate::tools::operation_history::record_process_collection(attempt, output);
        }
        let (post_tool_use_outcome, post_tool_workspace_mutated) = run_post_tool_hook(
            tool.as_ref(),
            &invocation,
            &parsed_function_arguments,
            &mut result,
            &dispatch_state,
        )
        .await;
        let post_hook_ran = post_tool_use_outcome.is_some();
        if let (Ok(result), Some(outcome)) = (&mut result, post_tool_use_outcome) {
            deliver_post_tool_use_outcome(&invocation, result, outcome).await;
        }

        // A cooperative runtime can finish teardown after cancellation has
        // already claimed the terminal outcome. Do not continue into
        // projection or persistence for that result.
        if dispatch_state.is_aborted() {
            // Cancellation owns the terminal outcome, not the handler's value.
            // Return its typed result directly to the cleanup supervisor.
            return result;
        }

        match result {
            Ok(result) => {
                let mut result = deliver_model_projection(
                    &invocation,
                    result,
                    parsed_function_arguments.as_ref(),
                    post_tool_workspace_mutated,
                )
                .await;
                settle_offer_eligibility(&mut result, &invocation.source, hook_rewrote_input || post_hook_ran);
                // Cancellation may win while projection or its bookkeeping is
                // pending. Its owner publishes the aborted terminal outcome.
                if dispatch_state.is_aborted() {
                    return Ok(result);
                }
                // If cancellation still wins here, it elected its own terminal
                // state; the handler's typed result stays in custody.
                if dispatch_state.try_complete()
                    && let Some(binding) = invocation.step_context.turn.agent_task_binding.get().and_then(Option::as_ref)
                    && binding.thread_id.as_deref() == Some(attempt.thread_id.as_str())
                    && result.outcome_for_logging() == ToolOutputOutcome::Success
                    && (!projection_is_provider_visible(&invocation.source)
                        || (!result.result.model_delivery_unavailable()
                            && result.model_projection.as_ref().is_none_or(|projection| {
                                !projection.projection_truncated && projection.omitted_sections == 0
                            })))
                {
                    match registered.native_name() {
                        Some("read_file" | "read_tool_output") => {
                            if let Some(signal) = result.result.sampling_request_signal() {
                                attempt.record_worker_observation(binding.attempt_id, Some(&signal));
                            }
                        }
                        Some("exec_command") => attempt.record_worker_observation(binding.attempt_id, None),
                        // Groups (inspect_files, inspect_git) dispatch their registered operations.
                        Some(name) if registered.authorization_class() == TypedToolClass::ReadSearch
                            && name != codex_tools::TOOL_SEARCH_TOOL_NAME => {
                            attempt.record_worker_observation(binding.attempt_id, None);
                        }
                        _ => {}
                    }
                }
                Ok(result)
            }
            // A cancellation that won retains every handler's recovery information.
            Err(err) if dispatch_state.try_complete() || dispatch_state.is_aborted() => Err(err),
            Err(_) => Err(FunctionCallError::RespondToModel(
                "tool cancelled after runtime cleanup".to_string(),
            )),
        }
    }

}
