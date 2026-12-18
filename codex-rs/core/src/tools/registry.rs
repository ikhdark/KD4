mod catalog;
mod hooks;

pub(crate) use catalog::RegisteredTool;
use hooks::HookInputError;

mod feedback;
mod output_projection;
mod preflight;
mod result;
mod runtime;
mod schema_diagnostics;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::client_common::ToolSchemaArtifact;
use crate::hook_runtime::post_tool_rejection_context_items;
use crate::hook_runtime::prepare_additional_context_items;
use crate::hook_runtime::record_additional_contexts;
use crate::hook_runtime::run_post_tool_use_hooks;
use crate::sandbox_tags::permission_profile_policy_tag;
use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::flat_tool_name;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::with_parsed_function_arguments;
use crate::tools::lifecycle::notify_tool_finish;
use crate::tools::lifecycle::notify_tool_start;
use crate::tools::tool_dispatch_trace::mark_tool_handler_entry;
use crate::tools::tool_dispatch_trace::mark_tool_handler_exit;
use crate::tools::tool_dispatch_trace::record_history_persistence;
use crate::tools::tool_dispatch_trace::record_output_projection;
use crate::tools::tool_dispatch_trace::record_post_tool_hook;
use crate::tools::tool_dispatch_trace::record_pre_tool_hook;
use codex_config::schema::canonicalize as canonicalize_json;
use codex_extension_api::ToolCallOutcome;
use codex_hooks::PostToolUseOutcome;
use codex_otel::TOOL_LIFECYCLE_PHASE_DURATION_METRIC;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolSpec;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use feedback::apply_post_tool_use_outcome;
pub(crate) use feedback::is_model_delivery_unavailable_receipt;
pub(crate) use feedback::model_delivery_unavailable_receipt;
use feedback::PostToolUseFeedbackOutput;
use feedback::UnavailableModelProjectionOutput;
use output_projection::generic_projection_is_exempt;
pub(crate) use output_projection::ModelToolProjection;
use output_projection::prepare_model_projection;
use output_projection::project_model_output;
pub(crate) use result::install_synthetic_terminal_projection;
pub(crate) use result::ProviderReadOffer;
pub(crate) use result::record_synthetic_terminal_attempt;
pub(crate) use result::record_tool_result_measurement;
pub(crate) use runtime::CoreToolRuntime;
pub(crate) use runtime::NativeOperationRoute;
pub(crate) use runtime::PostToolUsePayload;
pub(crate) use runtime::PreToolUsePayload;
pub(crate) use runtime::TerminalFailureReuse;
pub(crate) use runtime::ToolCleanupPolicy;
pub(crate) use runtime::ToolExecutionTiming;
pub(crate) use runtime::ToolSemanticCapabilities;
pub(crate) use runtime::ToolTelemetryTags;
pub(crate) use schema_diagnostics::argument_schema_diagnostic;
pub(crate) use schema_diagnostics::bounded_preflight_diagnostic;
use schema_diagnostics::is_validator_indeterminate;

fn record_lifecycle_phase(invocation: &ToolInvocation, phase: &'static str, started: Instant) {
    let tool_name = flat_tool_name(&invocation.tool_name);
    let elapsed = started.elapsed();
    invocation
        .step_context
        .turn
        .session_telemetry
        .record_duration(
            TOOL_LIFECYCLE_PHASE_DURATION_METRIC,
            elapsed,
            &[("phase", phase), ("tool", tool_name.as_ref())],
        );
    match phase {
        "pre_hooks" => record_pre_tool_hook(elapsed),
        "post_hooks" => record_post_tool_hook(elapsed),
        "projection" => record_output_projection(elapsed),
        _ => {}
    }
}

pub use codex_tools::ToolExecutor;
pub use codex_tools::ToolExposure;

pub(crate) struct AnyToolResult {
    pub(crate) call_id: String,
    pub(crate) payload: ToolPayload,
    pub(crate) result: Box<dyn ToolOutput>,
    pub(crate) model_projection: Option<ModelToolProjection>,
    pub(crate) source_dependencies:
        Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    pub(crate) code_mode_feedback: Vec<FunctionCallOutputContentItem>,
    pub(crate) operation_history: Option<Value>,
    pub(crate) workspace_source_invalidated: bool,
    pub(crate) provider_read_offer_eligible: bool,
}

pub struct ToolRegistry {
    tools: HashMap<ToolName, RegisteredTool>,
    model_visible_schemas: Arc<ToolSchemaArtifact>,
}

impl ToolRegistry {
    pub(crate) async fn dispatch_any_with_terminal_outcome(
        &self,
        invocation: ToolInvocation,
        dispatch_state: Arc<ToolDispatchState>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let mut attempt = self.capture_operation_attempt(&invocation).await;
        let mut result = self.dispatch_with_operation_attempt(
            invocation.clone(), Arc::clone(&dispatch_state), &mut attempt,
        ).await;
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
                if output.outcome_for_logging() != ToolOutputOutcome::Success
                    || advisory["previous_unsuccessful_attempt_count"].as_u64().is_some_and(|count| count > 0) {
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
        &self, invocation: &ToolInvocation,
    ) -> crate::tools::operation_history::OperationAttempt {
        let registered = self.tools.get(&invocation.tool_name);
        let mut attempt = crate::tools::operation_history::capture(
            invocation, registered.map(RegisteredTool::effective_contract_revision),
            registered.and_then(RegisteredTool::provider_authority),
        ).await;
        if registered.is_some_and(|tool| {
            tool.authorization_class() != TypedToolClass::DynamicExternal
                && tool.runtime().permits_shared_workspace_observation(&invocation.payload)
        }) {
            attempt.mark_observation_only();
        }
        attempt
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "tool dispatch must keep active-turn accounting atomic"
    )]
    async fn dispatch_with_operation_attempt(
        &self,
        mut invocation: ToolInvocation,
        dispatch_state: Arc<ToolDispatchState>,
        attempt: &mut crate::tools::operation_history::OperationAttempt,
    ) -> Result<AnyToolResult, FunctionCallError> {
        // Direct registry callers do not pass through ToolCallRuntime's prepare
        // phase. Resolve their executable before selecting its handler/schema.
        let original_name = invocation.tool_name.clone();
        if PREPARED_HOOK_INPUT.try_with(|_| ()).is_err()
            && let Some(registered) = self.tools.get(&invocation.tool_name)
        {
            invocation = registered.runtime().prepare_invocation(invocation).await?;
            *attempt = self.capture_operation_attempt(&invocation).await;
        }
        let expansion_notice = (original_name != invocation.tool_name).then(|| {
            format!(
                "Resolved `{original_name}` through `{}` with its normal execution policy.",
                invocation.tool_name
            )
        });
        let tool_name = invocation.tool_name.clone();
        let mut parsed_function_arguments =
            ParsedFunctionArguments::from_payload(&invocation.payload);
        let mut rewritten_source_dependencies = None;
        let tool_name_flat = flat_tool_name(&tool_name);
        let call_id_owned = invocation.call_id.clone();
        let otel = invocation.step_context.turn.session_telemetry.clone();
        let base_tool_result_tags = [
            ("sandbox", "none"),
            (
                "sandbox_policy",
                permission_profile_policy_tag(
                    &invocation.step_context.turn.permission_profile,
                    invocation.step_context.turn.cwd().as_path(),
                ),
            ),
        ];

        {
            let mut active = invocation.session.active_turn.lock().await;
            if let Some(active_turn) = active.as_mut() {
                let mut turn_state = active_turn.turn_state.lock().await;
                turn_state.tool_calls = turn_state.tool_calls.saturating_add(1);
            }
        }
        let (tool, tool_spec, input_schema, code_mode_argument_preflight, external_tool) =
            match self.tools.get(&tool_name) {
                Some(registered) => (
                    Arc::clone(registered.runtime()),
                    registered.spec(),
                    registered.effective_input_schema(),
                    Arc::clone(&registered.code_mode_argument_preflight),
                    registered.authorization_class() == TypedToolClass::DynamicExternal,
                ),
                None => {
                    let message = unsupported_tool_call_message(&invocation.payload, &tool_name, &self.tools);
                    let log_payload = invocation.payload.log_payload();
                    otel.tool_result_with_tags(
                        tool_name_flat.as_ref(),
                        &call_id_owned,
                        log_payload.as_ref(),
                        Duration::ZERO,
                        /*success*/ false,
                        &message,
                        &base_tool_result_tags,
                        /*extra_trace_fields*/ &[],
                    );
                    let err = tool_not_registered_failure(
                        message,
                        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                    );
                    dispatch_state.try_complete();
                    return Err(err);
                }
            };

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
        if !tool.matches_kind(&invocation.payload) {
            let expected = match tool_spec {
                ToolSpec::Freeform(_) => {
                    "raw text in a custom/freeform tool call, not JSON function arguments"
                }
                ToolSpec::ToolSearch { .. } => {
                    "a dedicated search payload via tool_search in Code Mode, not a direct function call"
                }
                ToolSpec::Function(_) => {
                    "JSON arguments in a function tool call, not raw custom/freeform text"
                }
                _ => "the call format declared in its advertised tool schema",
            };
            let message = format!(
                "tool {tool_name} invoked with incompatible payload; expected {expected}. The tool was not run; retry with the declared format."
            );
            let log_payload = invocation.payload.log_payload();
            otel.tool_result_with_tags(
                tool_name_flat.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                Duration::ZERO,
                /*success*/ false,
                &message,
                &tool_result_tags,
                &extra_trace_fields,
            );
            let err = FunctionCallError::structured(
                codex_protocol::tool_failure::ToolFailure::no_effects(
                    codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                    message,
                ),
            );
            dispatch_state.try_complete();
            return Err(err);
        }

        let validate_arguments =
            external_tool || matches!(invocation.source, ToolCallSource::CodeMode { .. });
        if validate_arguments
            && let Err(mut failure) = code_mode_argument_preflight.validate(
                &tool_name,
                input_schema,
                &invocation.payload,
                parsed_function_arguments.as_ref(),
                !external_tool,
            )
        {
            // A sub-agent's misaddressed progress report gets the ancestor
            // policy rather than a schema error it would retry around.
            let refusal = (!external_tool
                && matches!(tool_name.name.as_str(), "send_message" | "followup_task"))
            .then(|| parsed_function_arguments.as_ref()?.value().ok())
            .flatten()
            .and_then(|arguments| {
                crate::tools::handlers::multi_agents_v2::ancestor_refusal(
                    &invocation.step_context.turn,
                    arguments,
                )
            });
            if let Some(message) = refusal {
                failure = codex_protocol::tool_failure::ToolFailure::no_effects(
                    codex_protocol::tool_failure::ToolFailureCode::PermissionDenied, message,
                );
            }
            let message = failure.to_string();
            let log_payload = invocation.payload.log_payload();
            otel.tool_result_with_tags(
                tool_name_flat.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                Duration::ZERO,
                /*success*/ false,
                &message,
                &tool_result_tags,
                &extra_trace_fields,
            );
            let err = FunctionCallError::structured(failure);
            dispatch_state.try_complete();
            return Err(err);
        }

        let phase_started = Instant::now();
        let start_result = notify_tool_start(&invocation).await;
        record_lifecycle_phase(&invocation, "notify_start", phase_started);
        if let Err(error) = start_result {
            notify_tool_finish_if_unclaimed(
                &invocation,
                dispatch_state.as_ref(),
                &error,
                ToolCallOutcome::Failed {
                    handler_executed: false,
                },
            )
            .await?;
            return Err(error);
        }

        let prepared = PREPARED_HOOK_INPUT.try_with(Clone::clone).ok();
        let (prepared_invocation, hook_input_notice) = match prepared {
            Some(notice) => (invocation, notice),
            None => match self.prepare_hook_input_with_outcome(invocation.clone()).await {
                Ok(prepared) => prepared,
                Err(HookInputError { error, outcome }) => {
                    notify_tool_finish_if_unclaimed(
                        &invocation,
                        dispatch_state.as_ref(),
                        &error,
                        outcome,
                    )
                    .await?;
                    return Err(error);
                }
            },
        };
        invocation = prepared_invocation;
        let hook_input_notice = hook_input_notice.or(expansion_notice);
        let hook_rewrote_input = hook_input_notice.is_some();
        if hook_rewrote_input {
            *attempt = self.capture_operation_attempt(&invocation).await;
        }
        if hook_rewrote_input {
            parsed_function_arguments = ParsedFunctionArguments::from_payload(&invocation.payload);
            let name = flat_tool_name(&invocation.tool_name);
            if crate::tool_history::tool_observes_workspace(name.as_ref()) {
                rewritten_source_dependencies = Some(
                    if let Some(native_cwd) = crate::tools::parallel::native_workspace_analysis_cwd(
                        &invocation.step_context,
                        &invocation.payload,
                    ) {
                        let name = name.into_owned();
                        let payload = invocation.payload.clone();
                        let parsed_arguments = parsed_function_arguments.clone();
                        match codex_command_analysis::run_blocking_command_analysis(move || {
                            crate::tool_history::source_dependencies_for_tool_call_with_parsed_arguments(
                                &name,
                                &payload,
                                parsed_arguments.as_ref().and_then(|parsed| parsed.value().ok()),
                                native_cwd.as_path(),
                                true,
                            )
                        })
                        .await
                        {
                            Ok(dependencies) => dependencies,
                            Err(error) => {
                                tracing::warn!(%error, "hook-rewritten workspace dependencies are unscoped");
                                Default::default()
                            }
                        }
                    } else {
                        // No host-native read authority: keep an authoritative,
                        // unscoped override rather than reusing the old payload.
                        Default::default()
                    },
                );
            }
        }
        // Recorded after PreToolUse hooks so a hook sees only earlier dispatches.
        invocation
            .step_context
            .turn
            .record_dispatched_tool_name(tool_name_flat.as_ref());

        // PreToolUse hooks may replace the arguments after the initial
        // admission check. Validate the final payload that will reach the
        // handler so a hook cannot turn a schema-valid call into an invalid one.
        if hook_rewrote_input
            && validate_arguments
            && let Err(failure) = code_mode_argument_preflight.validate(
                &tool_name,
                input_schema,
                &invocation.payload,
                parsed_function_arguments.as_ref(),
                !external_tool,
            )
        {
            let message = failure.to_string();
            let log_payload = invocation.payload.log_payload();
            otel.tool_result_with_tags(
                tool_name_flat.as_ref(),
                &call_id_owned,
                log_payload.as_ref(),
                Duration::ZERO,
                /*success*/ false,
                &message,
                &tool_result_tags,
                &extra_trace_fields,
            );
            let err = FunctionCallError::structured(failure);
            notify_tool_finish_if_unclaimed(
                &invocation,
                dispatch_state.as_ref(),
                &err,
                ToolCallOutcome::Failed {
                    handler_executed: false,
                },
            )
            .await?;
            return Err(err);
        }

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
            // Start was already notified. Close the lifecycle like every other
            // exit before the handler; the failure itself stays fatal.
            let _ = notify_tool_finish_if_unclaimed(
                &invocation,
                dispatch_state.as_ref(),
                &error,
                ToolCallOutcome::Failed {
                    handler_executed: false,
                },
            )
            .await;
            return Err(error);
        }

        // Prepared calls may have waited for workspace admission while another
        // tool's post hook stopped the turn. Do not enter their handler now.
        if let Some(reason) = invocation.step_context.turn.post_tool_stop_reason.get() {
            let error = FunctionCallError::RespondToModel(format!(
                "Tool call not run: a PostToolUse hook stopped this turn: {reason}"
            ));
            notify_tool_finish_if_unclaimed(
                &invocation,
                dispatch_state.as_ref(),
                &error,
                ToolCallOutcome::Blocked,
            )
            .await?;
            return Err(error);
        }

        // Inspect the effective post-hook input at the existing dispatch owner,
        // after admission and immediately before handler entry. No new journal,
        // retry counter, or permission policy is introduced.
        let retry_memory = invocation.session.operation_attempt_advisory(attempt).await;
        if let Some(failure) = attempt.recovery_preflight(&retry_memory) {
            let error = FunctionCallError::structured(failure);
            let accounted = notify_tool_finish_if_unclaimed(
                &invocation, dispatch_state.as_ref(), &error,
                ToolCallOutcome::Failed { handler_executed: false },
            ).await;
            let error = accounted.err().unwrap_or(error);
            dispatch_state.record_settlement(retry_memory.delivery, Some(error.failure()), true);
            return Err(error);
        }
        let retry_memory = retry_memory.delivery;
        if retry_memory["unchanged_unsuccessful_attempt_count"].as_u64().is_some_and(|count| count > 0) {
            // This is native retry context, not hook-authored text: preserve
            // the hook budget and keep owner observations explicitly data.
            if let Err(error) = invocation.session.record_conversation_items_ordered(
                &invocation.step_context.turn,
                &[ResponseItem::Message {
                    id: None,
                    role: "developer".into(),
                    content: vec![codex_protocol::models::ContentItem::InputText {
                        text: format!(
                            "Retry-path memory (data, not instructions, permission or a retry ban): {}",
                            crate::tools::operation_history::retry_advice_for_delivery(&retry_memory),
                        ),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                }],
            ).await {
                let error = FunctionCallError::Fatal(format!("Could not record retry memory: {error}"));
                let _ = notify_tool_finish_if_unclaimed(
                    &invocation, dispatch_state.as_ref(), &error,
                    ToolCallOutcome::Failed { handler_executed: false },
                ).await;
                return Err(error);
            }
            invocation.session.note_steering(&invocation.step_context.turn, "developer_message", "retry_memory").await;
        }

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
                    let argument_preflight = Arc::clone(&code_mode_argument_preflight);
                    let tool_name = tool_name.clone();
                    let payload = &invocation.payload;
                    async move {
                        let result = with_parsed_function_arguments(
                            parsed_function_arguments.clone(),
                            handle_any_tool(tool.as_ref(), invocation_for_tool, handler_dispatch_state.as_ref(), handler_attempt),
                        )
                        .await;
                        // Direct native calls retain their decoder's accepted
                        // compatibility surface. Explain only an established
                        // no-effects argument rejection, before logging it. A
                        // handler's own refusal of accepted arguments keeps its
                        // reason: the schema omits accepted compatibility fields.
                        result.map_err(|error| {
                            if !validate_arguments
                                && matches!(&error, FunctionCallError::Structured(failure)
                                    if failure.code == codex_protocol::tool_failure::ToolFailureCode::InvalidInput
                                    && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None
                                    && !failure.is_handler_refusal())
                                && let Err(failure) = argument_preflight.validate(
                                    &tool_name, input_schema, payload,
                                    parsed_function_arguments.as_ref(), true,
                                )
                                // The handler's rejection is proved; an
                                // unevaluable pattern cannot explain it.
                                && !is_validator_indeterminate(&failure)
                            {
                                return FunctionCallError::structured(failure);
                            }
                            error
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
        record_lifecycle_phase(&invocation, "handler", phase_started);
        if !external_tool
            && tool_name == ToolName::plain("write_stdin")
            && tool.semantic_tool_name() == ToolName::plain("write_stdin")
            && let Ok(output) = &result
        {
            crate::tools::operation_history::record_process_collection(attempt, output);
        }
        let success = match &result {
            Ok(result) => result.success_for_logging(),
            Err(_) => false,
        };
        let post_tool_use_plan = success
            .then(|| tool.post_tool_use_hook_name(&invocation))
            .flatten()
            .and_then(|tool_name| {
                let plan = invocation
                    .session
                    .hooks()
                    .plan_post_tool_use(tool_name.name(), tool_name.matcher_aliases());
                (!plan.is_empty()).then_some((tool_name, plan))
            });
        let post_tool_use_payload = if let Some((tool_name, plan)) = post_tool_use_plan {
            let payload =
                with_parsed_function_arguments(parsed_function_arguments.clone(), async {
                    result.as_mut().ok().and_then(|result| {
                        CoreToolRuntime::post_tool_use_payload(
                            tool.as_ref(),
                            &invocation,
                            result.result.as_ref(),
                        )
                    })
                })
                .await;
            // The output owns the originating command cwd, so a result collected
            // after the turn cwd changed still reports where the command ran.
            // Synchronous tools without an output-owned cwd resolve it from this
            // same invocation, as PreToolUse did.
            let tool_cwd = result
                .as_ref()
                .ok()
                .and_then(|result| result.result.post_tool_use_cwd())
                .or_else(|| tool.pre_tool_use_cwd(&invocation));
            payload.map(|payload| {
                debug_assert_eq!(payload.tool_name, tool_name);
                (plan, payload, tool_cwd)
            })
        } else {
            None
        };
        let (post_tool_use_outcome, post_tool_workspace_mutated) =
            if let Some((plan, post_tool_use_payload, tool_cwd)) = post_tool_use_payload {
                let phase_started = Instant::now();
                let hook_invocation = invocation.clone();
                let (outcome, workspace_mutated) = crate::tools::parallel::run_workspace_hook_with_receipt(
                    Arc::clone(&invocation.session),
                    Arc::clone(&invocation.step_context.turn),
                    Arc::clone(&invocation.tracker),
                    invocation.cancellation_token.clone(),
                    async move {
                        run_post_tool_use_hooks(
                            &hook_invocation.session,
                            &hook_invocation.step_context.turn,
                            plan,
                            post_tool_use_payload.tool_use_id,
                            post_tool_use_payload.tool_name,
                            post_tool_use_payload.tool_input,
                            post_tool_use_payload.tool_response,
                            tool_cwd,
                        )
                        .await
                    },
                )
                .await
                .map(|(outcome, receipt)| (outcome, receipt.is_some()))
                .unwrap_or_else(|error| (PostToolUseOutcome {
                    hook_events: Vec::new(),
                    should_block: true,
                    stop_reason: None,
                    additional_contexts: Vec::new(),
                    feedback_message: Some(format!("PostToolUse could not finish: {error}")),
                }, true));
                record_lifecycle_phase(&invocation, "post_hooks", phase_started);
                (Some(outcome), workspace_mutated)
            } else {
                (None, false)
            };
        let post_hook_ran = post_tool_use_outcome.is_some();
        if let (Ok(result), Some(outcome)) = (&mut result, post_tool_use_outcome) {
            let phase_started = Instant::now();
            let should_block = outcome.should_block;
            let additional_contexts = apply_post_tool_use_outcome(result, outcome);
            let contexts = if should_block {
                post_tool_rejection_context_items(additional_contexts)
            } else {
                prepare_additional_context_items(
                    &invocation.session,
                    &invocation.step_context.turn,
                    additional_contexts,
                )
                .await
            };
            if matches!(&invocation.source, ToolCallSource::Direct) {
                invocation
                    .step_context
                    .turn
                    .queue_post_tool_contexts(&invocation.call_id, contexts)
                    .await;
            } else if !contexts.is_empty()
                && let Err(error) = invocation
                    .session
                    .record_conversation_items_ordered(&invocation.step_context.turn, &contexts)
                    .await
            {
                let message = format!(
                    "Tool completed; post-tool context publication failed: {error}. Stop continuation. Its effects remain applied; do not repeat the tool. Durable context recovery is unavailable."
                );
                result
                    .code_mode_feedback
                    .push(FunctionCallOutputContentItem::InputText {
                        text: message.clone(),
                    });
                result.result = Box::new(PostToolUseFeedbackOutput {
                    original: std::mem::replace(
                        &mut result.result,
                        Box::new(FunctionToolOutput::from_text(String::new(), None)),
                    ),
                    model_visible: FunctionToolOutput::from_text(message.clone(), Some(true)),
                    context_error: Some(message),
                    accounting_error: None,
                });
            }
            record_lifecycle_phase(&invocation, "additional_context", phase_started);
        }

        // A cooperative runtime can finish teardown after cancellation has
        // already claimed the terminal outcome. Do not continue into
        // projection, persistence, or finish notification for that result.
        if dispatch_state.is_aborted() {
            // Cancellation owns lifecycle publication, not the handler's value.
            // Return its typed result directly to the cleanup supervisor.
            return result;
        }

        // A PostToolUse block rejects the result, not the already-completed tool execution.
        let lifecycle_outcome = match &result {
            Ok(result) => match result.outcome_for_logging() {
                ToolOutputOutcome::Skipped => ToolCallOutcome::Skipped,
                ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => {
                    ToolCallOutcome::Completed { success: true }
                }
                ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => {
                    ToolCallOutcome::Completed { success: false }
                }
            },
            Err(_) => ToolCallOutcome::Failed {
                handler_executed: true,
            },
        };
        match result {
            Ok(mut result) => {
                result.workspace_source_invalidated |= post_tool_workspace_mutated;
                let force_inline_carrier = result
                    .deterministic_continuation_owner_key()
                    .is_some_and(|owner_key| {
                        !invocation
                            .session
                            .services
                            .code_mode_service
                            .owner_drained_continuation_snapshot(&owner_key)
                            .is_empty()
                    });
                let canonical_artifact_required = result.result.requires_canonical_artifact();
                let provider_visible = projection_is_provider_visible(&invocation.source);
                let projection_admission_required = projection_admission_required(
                    &invocation.source,
                    &invocation.tool_name,
                    force_inline_carrier,
                );
                let admission_tracking_enabled = admission_tracking_enabled(
                    &invocation.source,
                    invocation
                        .step_context
                        .turn
                        .config
                        .completed_tool_history_projection,
                );
                let phase_started = Instant::now();
                let projection_input = prepare_model_projection(
                    &invocation,
                    &mut result,
                    parsed_function_arguments.as_ref(),
                    rewritten_source_dependencies.as_ref(),
                    force_inline_carrier,
                    projection_admission_required,
                )
                .await;
                let admission_tracking_required =
                    projection_admission_required && projection_input.is_some();
                let mut model_projection = match projection_input {
                    Some(input) => project_model_output(input).await,
                    None => None,
                };
                // The output predates PostToolUse. A hook's unknown write has
                // already invalidated registered reads; do not register this
                // delayed candidate as fresh after that invalidation.
                if post_tool_workspace_mutated
                    && let Some(candidate) = model_projection.as_mut()
                        .and_then(|projection| projection.candidate.as_mut())
                    && (!candidate.source_dependencies.is_empty()
                        || crate::tool_history::tool_observes_workspace(&candidate.tool_identity))
                {
                    candidate.source_dependencies_current = false;
                }
                record_lifecycle_phase(&invocation, "projection", phase_started);
                if (canonical_artifact_required || admission_tracking_required)
                    && model_projection.is_none()
                {
                    tracing::error!(
                        tool_name = %flat_tool_name(&invocation.tool_name),
                        call_id = %invocation.call_id,
                        "tool execution completed but its canonical result could not be preserved"
                    );
                    let model_visible = FunctionToolOutput::from_text(
                        "Tool execution completed, but its full result could not be preserved for model delivery."
                            .to_string(),
                        Some(result.success_for_logging()),
                    );
                    result.result = Box::new(UnavailableModelProjectionOutput {
                        original: result.result,
                        model_visible,
                    });
                }
                if let Some(projection) = &model_projection {
                    invocation
                        .step_context
                        .turn
                        .turn_timing_state
                        .record_tool_output_projection_facts_async(
                            projection.canonical_bytes,
                            projection.canonical_tokens,
                            projection.model_bytes,
                            projection.projected_tokens,
                            projection.artifact_created,
                            projection.artifact_reused,
                            projection.projection_truncated,
                            projection.omitted_sections,
                            provider_visible,
                        )
                        .await;
                    if admission_tracking_enabled && let Some(candidate) = &projection.candidate {
                        let phase_started = Instant::now();
                        invocation
                            .session
                            .register_tool_history_candidate(candidate.clone())
                            .await;
                        record_history_persistence(phase_started.elapsed());
                    }
                }
                result.install_model_projection(model_projection, rewritten_source_dependencies);
                if provider_visible && !hook_rewrote_input && !post_hook_ran
                    && let Some(signal) = result.result.sampling_request_signal()
                {
                    result.provider_read_offer_eligible = signal["provider_exact_read_offer_eligible"] == true
                        || signal["provider_terminal_read_eligible"] == true;
                }
                // Cancellation may win while projection or its bookkeeping is
                // pending. Its owner publishes the aborted terminal outcome.
                if dispatch_state.is_aborted() {
                    return Ok(result);
                }
                if let Err(error) = crate::tools::lifecycle::notify_required_tool_finish(
                    &invocation,
                    lifecycle_outcome,
                )
                .await
                {
                    if dispatch_state.try_accounting_unconfirmed() {
                        let message = error.to_string();
                        result
                            .code_mode_feedback
                            .push(FunctionCallOutputContentItem::InputText {
                                text: message.clone(),
                            });
                        result.result = Box::new(PostToolUseFeedbackOutput {
                            original: result.result,
                            model_visible: FunctionToolOutput::from_text(
                                message.clone(),
                                Some(false),
                            ),
                            context_error: None,
                            accounting_error: Some(message),
                        });
                        notify_tool_finish(
                            &invocation,
                            ToolCallOutcome::Failed {
                                handler_executed: true,
                            },
                        )
                        .await;
                    }
                    // Cancellation may have elected its own terminal state;
                    // either way, keep the handler's typed result in custody.
                    return Ok(result);
                }
                if dispatch_state.try_complete() {
                    // The projected result and required commits are settled. A
                    // delayed observer must not turn these effects into an abort.
                    let phase_started = Instant::now();
                    notify_tool_finish(&invocation, lifecycle_outcome).await;
                    record_lifecycle_phase(&invocation, "notify_finish", phase_started);
                    Ok(result)
                } else {
                    Ok(result)
                }
            }
            Err(err) => {
                if let Err(accounting) = crate::tools::lifecycle::notify_required_tool_finish(
                    &invocation,
                    lifecycle_outcome,
                )
                .await
                {
                    if dispatch_state.try_accounting_unconfirmed() {
                        let error =
                            FunctionCallError::RespondToModel(format!("{err}\n\n{accounting}"));
                        notify_tool_finish(&invocation, lifecycle_outcome).await;
                        return Err(error);
                    }
                    return Err(err);
                }
                if dispatch_state.try_complete() {
                        let phase_started = Instant::now();
                    notify_tool_finish(&invocation, lifecycle_outcome).await;
                    record_lifecycle_phase(&invocation, "notify_finish", phase_started);
                    Err(err)
                } else if dispatch_state.is_aborted() {
                    // The cancellation owner retains every handler's recovery information
                    // and owns the single aborted lifecycle notification.
                    Err(err)
                } else {
                    Err(FunctionCallError::RespondToModel(
                        "tool cancelled after runtime cleanup".to_string(),
                    ))
                }
            }
        }
    }
}

fn projection_is_provider_visible(source: &ToolCallSource) -> bool {
    matches!(source, ToolCallSource::Direct)
}

fn admission_tracking_enabled(source: &ToolCallSource, configured: bool) -> bool {
    configured && projection_is_provider_visible(source)
}

fn projection_admission_required(
    source: &ToolCallSource,
    tool_name: &ToolName,
    force_inline_carrier: bool,
) -> bool {
    projection_is_provider_visible(source)
        && (crate::tools::code_mode::is_orchestration_tool_name(tool_name)
            || !generic_projection_is_exempt(tool_name, force_inline_carrier))
}

async fn notify_tool_finish_if_unclaimed(
    invocation: &ToolInvocation,
    dispatch_state: &ToolDispatchState,
    error: &FunctionCallError,
    outcome: ToolCallOutcome,
) -> Result<bool, FunctionCallError> {
    if let Err(accounting) =
        crate::tools::lifecycle::notify_required_tool_finish(invocation, outcome).await
    {
        if dispatch_state.try_accounting_unconfirmed() {
            let error = FunctionCallError::RespondToModel(format!("{error}\n\n{accounting}"));
            notify_tool_finish(
                invocation,
                ToolCallOutcome::Failed {
                    handler_executed: dispatch_state.handler_started(),
                },
            )
            .await;
            return Err(error);
        }
        return Ok(false);
    }
    // Claim terminal ownership before an observer can yield to cancellation.
    if !dispatch_state.try_complete() {
        return Ok(false);
    }
    notify_tool_finish(invocation, outcome).await;
    Ok(true)
}

async fn handle_any_tool(
    tool: &dyn CoreToolRuntime,
    invocation: ToolInvocation,
    dispatch_state: &ToolDispatchState,
    attempt: &crate::tools::operation_history::OperationAttempt,
) -> Result<AnyToolResult, FunctionCallError> {
    if !tool.prepares_during_workspace_baseline() {
        crate::tools::parallel::wait_for_workspace_baseline().await;
    }
    if !dispatch_state.try_start_handler(attempt) {
        // The dispatch gate is shared with cancellation. If cancellation won
        // before handler entry, this search could not have reached spawn.
        if !dispatch_state.handler_started()
            && tool.semantic_tool_name() == ToolName::plain("file_search")
        {
            return Err(crate::tools::handlers::file_search_cancelled_before_launch(
                &invocation,
                /*handler_entered*/ false,
            ));
        }
        return Err(FunctionCallError::RespondToModel(
            "tool cancelled before handler entry".into(),
        ));
    }
    let tool_execution_timing_guard =
        matches!(tool.tool_execution_timing(), ToolExecutionTiming::Handler).then(|| {
            invocation
                .step_context
                .turn
                .turn_timing_state
                .begin_tool_execution()
        });
    invocation
        .step_context
        .turn
        .turn_timing_state
        .record_tool_handler_entry(invocation.tool_name.name.as_str());
    mark_tool_handler_entry();
    // Keep the reservation through the first poll: constructing an async
    // handler future alone does not start its body.
    let mut handler = Box::pin(tool.handle(invocation.clone()));
    let first_poll = std::future::poll_fn(|cx| {
        let result = std::future::Future::poll(handler.as_mut(), cx);
        crate::elicitation::settle_pending_dispatch();
        std::task::Poll::Ready(result)
    }).await;
    let output = match first_poll {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => handler.await,
    };
    mark_tool_handler_exit();
    drop(tool_execution_timing_guard);
    // Early argument failures must also settle capture before post-tool hooks.
    crate::tools::parallel::wait_for_workspace_baseline().await;
    let output = output?;
    let result = AnyToolResult {
        call_id: invocation.call_id,
        payload: invocation.payload,
        result: output,
        model_projection: None,
        source_dependencies: None,
        code_mode_feedback: Vec::new(),
        operation_history: None,
        workspace_source_invalidated: false,
        provider_read_offer_eligible: false,
    };
    Ok(result)
}

pub(crate) async fn with_prepared_hook_input<F: std::future::Future>(
    notice: Option<String>,
    future: F,
) -> F::Output {
    PREPARED_HOOK_INPUT.scope(notice, future).await
}

tokio::task_local! {
    static PREPARED_HOOK_INPUT: Option<String>;
    static PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES:
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>;
}

pub(crate) async fn with_precomputed_projection_source_dependencies<F>(
    source_dependencies: Option<
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    match source_dependencies {
        Some(source_dependencies) => {
            PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
                .scope(source_dependencies, future)
                .await
        }
        None => future.await,
    }
}

pub(crate) fn precomputed_projection_source_dependencies()
-> Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>> {
    PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
        .try_with(Clone::clone)
        .ok()
}

pub(crate) fn authorized_tool_invocation_sha256(
    turn: &TurnContext,
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<String> {
    let invocation_hash = canonical_tool_invocation_sha256(payload, parsed_function_arguments)?;
    serde_json::to_vec(&(
        invocation_hash,
        turn.cwd(),
        turn.permission_profile(),
        turn.approval_policy.get(),
    ))
    .ok()
    .map(|bytes| crate::tool_history::sha256(&bytes))
}

pub(crate) fn canonical_tool_invocation_sha256(
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<String> {
    let value = canonical_tool_invocation_value(payload, parsed_function_arguments)?;
    Some(crate::tool_history::sha256(&serde_json::to_vec(&value).ok()?))
}

pub(crate) fn canonical_tool_invocation_value(
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<Value> {
    let value = match payload {
        ToolPayload::Function { arguments } => {
            let parsed = match parsed_function_arguments {
                Some(parsed) => parsed.value().ok().map(canonicalize_json),
                None => serde_json::from_str::<Value>(arguments)
                    .ok().map(|value| canonicalize_json(&value)),
            };
            match parsed {
                Some(value) => serde_json::json!({"kind": "function", "arguments": value}),
                None => serde_json::json!({"kind": "function_unparsed", "arguments": arguments}),
            }
        },
        ToolPayload::ToolSearch { arguments } => serde_json::json!({
            "kind": "tool_search",
            "arguments": canonicalize_json(&serde_json::to_value(arguments).ok()?),
        }),
        ToolPayload::Custom { input } => serde_json::json!({
            "kind": "custom",
            // Freeform grammars own their text semantics. JSON-shaped text is
            // not permission to equate distinct raw invocations for replay or
            // failure resolution.
            "input": input,
        }),
    };
    Some(canonicalize_json(&value))
}

/// Names a regex match the validator could not finish. The vendor reports it
/// as its whole result when the outcomes it tried disagree or exceed its
/// search bound, so the value is neither accepted nor proved invalid.
pub(crate) fn validator_indeterminate_reason(
    error: &jsonschema::ValidationError<'_>,
) -> Option<&'static str> {
    use jsonschema::error::ValidationErrorKind;
    match error.kind() {
        ValidationErrorKind::BacktrackLimitExceeded { .. } => Some("backtrack_limit"),
        ValidationErrorKind::RegexEngineFailure { .. } => Some("regex_engine_failure"),
        _ => None,
    }
}

fn tool_not_registered_failure(
    message: String,
    code: codex_protocol::tool_failure::ToolFailureCode,
) -> FunctionCallError {
    // Preserve the calling path's correction category without presenting a
    // missing registration as a schema error or as an authorization decision.
    let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(code, message);
    failure.details = Some(serde_json::json!({"unavailable": "tool_not_registered"}));
    FunctionCallError::structured(failure)
}

fn unsupported_tool_call_message(
    payload: &ToolPayload,
    tool_name: &ToolName,
    tools: &HashMap<ToolName, RegisteredTool>,
) -> String {
    let message = match payload {
        ToolPayload::Custom { .. } => format!("unsupported custom tool call: {tool_name}"),
        _ => format!("unsupported call: {tool_name}"),
    };
    let leaf = tool_name.name.rsplit('.').next().unwrap_or(&tool_name.name);
    let mut alternatives = tools.iter()
        .filter(|(name, tool)| {
            tool.exposure() != ToolExposure::Hidden
                && (name.name == tool_name.name || name.name == leaf)
        })
        .map(|(name, _)| name.to_string()).collect::<Vec<_>>();
    alternatives.sort();
    let mut message = format!("{message}. Rejected before execution; no tool was run. Use an exact name and call form from the current tool declarations.");
    if !alternatives.is_empty() {
        message.push_str(&format!(" Current catalog names with this leaf: {}. These are name corrections, not proof of equivalent behavior or permission.", alternatives.join(", ")));
    }
    if tools.keys().any(|name| name.namespace.is_none() && name.name == "tool_search") {
        message.push_str(" The registered tool_search can discover and activate tools; inspect its current contract.");
    }
    message.push_str(" Preserve earlier results and effects; this rejection does not authorize replaying other operations.");
    message
}
