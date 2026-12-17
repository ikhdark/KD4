use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
use crate::unified_exec::WriteStdinRequest;
use codex_async_utils::OrCancelExt;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TerminalInteractionEvent;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use std::sync::Arc;

use super::super::shell_spec::create_write_stdin_tool_with_max_timeout;
use super::post_unified_exec_tool_use_payload;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteStdinArgs {
    // The model is trained on `session_id`.
    session_id: u32,
    #[serde(default)]
    incarnation: Option<uuid::Uuid>,
    #[serde(default)]
    chars: String,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default)]
    quiet_on_success: bool,
    #[serde(default)]
    wait_for_output: Option<bool>,
    #[serde(default)]
    terminate: bool,
    #[serde(default)]
    close_stdin: bool,
    #[serde(default)]
    acknowledge_only: bool,
    #[serde(default)]
    status_only: bool,
    #[serde(default)]
    recover_streams: bool,
    #[serde(default, rename = "__codex_record_build_wait_timeout")]
    record_build_wait_timeout: bool,
    #[serde(default)]
    event_filter: Option<crate::unified_exec::ProcessEventFilter>,
}

impl WriteStdinArgs {
    fn waits_for_output(&self) -> bool {
        self.wait_for_output.unwrap_or_else(|| {
            self.chars.is_empty() && self.yield_time_ms.is_none() && !self.terminate && !self.close_stdin
        })
    }
}

pub struct WriteStdinHandler {
    max_timeout_ms: u64,
}

impl WriteStdinHandler {
    pub(crate) fn new(max_timeout_ms: u64) -> Self {
        Self { max_timeout_ms }
    }
}

impl Default for WriteStdinHandler {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
    }
}

impl ToolExecutor<ToolInvocation> for WriteStdinHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("write_stdin")
    }

    fn spec(&self) -> ToolSpec {
        create_write_stdin_tool_with_max_timeout(self.max_timeout_ms)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            let result = self.handle_call(invocation).await;
            tracing::info!(event.name = "codex.unified_exec.handler_elapsed", tool = "write_stdin",
                end_to_end_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                transport_success = result.is_ok(), endpoint = "handler_return",
                "handler elapsed includes queueing and finalization; distinct from observation wall_time");
            result
        })
    }
}

fn completed_process_output(
    mut result: serde_json::Value,
    args: &WriteStdinArgs,
) -> Box<dyn crate::tools::context::ToolOutput> {
    let executor_sandbox_denial = result
        .pointer("/tool_failure/details/permission_denial/source")
        .and_then(serde_json::Value::as_str)
        == Some("executor_sandbox");
    let success = if executor_sandbox_denial {
        result["success"] = false.into();
        Some(false)
    } else {
        result["success"].as_bool()
    };
    let retained_size = result["raw_output_artifact_bytes"].as_u64();
    let artifact_id = result["raw_output_artifact_id"].as_str().map(str::to_owned);
    if let (Some(bytes), Some(artifact_id)) = (retained_size, artifact_id) {
        if bytes > 0 {
            let cap = args.max_output_tokens
                .map(|tokens| (tokens as u64).saturating_mul(4))
                .unwrap_or(4096)
                .min(bytes);
            let selector = serde_json::json!({"kind": "bytes", "start": 0, "end": cap});
            result["recovery_selector"] = selector.clone();
            result["recovery"] = serde_json::json!({"tool": "read_tool_output", "arguments": {
                "artifact_id": artifact_id, "selectors": [selector],
            }});
        }
        if args.quiet_on_success && success == Some(true) && result["exit_code"] == 0
            && result["output_drained"] == true && result["retained_artifact_complete"] == true
        {
            result["quiet_on_success_applied"] = true.into();
        }
    }
    // Exact stream recovery requires a stream-indexed owner receipt. A
    // historical result may contain only a mixed log or checkpoint metadata.
    if args.recover_streams && result["streams_complete"] != true {
        result["streams_complete"] = false.into();
        result["stream_recovery_status"] = "exact separate streams were not retained or have expired; the mixed log is not a substitute".into();
    }
    let mut retained_signal = result.as_object_mut()
        .and_then(|result| result.remove("_sampling_request_signal"))
        .or_else(|| (success == Some(false)).then(|| serde_json::json!({
            "outcome": "failure",
            "failure": {"fingerprint": "unified_exec.completed_process_recovery"}
        })));
    if let Some(success) = success
        && result["process_exited"] == true
    {
        let signal = retained_signal.get_or_insert_with(|| serde_json::json!({}));
        // Do not overwrite the owner's verdict (e.g. confirmed cancellation).
        if executor_sandbox_denial || !signal["collected_command_passed"].is_boolean() {
            signal["collected_command_passed"] = serde_json::json!(success && result["exit_code"] == 0);
        }
        if result["output_drained"] == false {
            signal["command_log_capture_incomplete"] = serde_json::json!(true);
        }
    }
    let output = if success.is_none() {
        // Checkpoint-only recovery proves exit, not success or failure.
        // Preserve the evidence as data without certifying the operation.
        codex_tools::JsonToolOutput::skipped(result).with_code_mode_failure_as_data()
    } else if executor_sandbox_denial {
        codex_tools::JsonToolOutput::with_success(result, Some(false))
            .with_code_mode_failure_as_data()
    } else {
        codex_tools::JsonToolOutput::with_success(result, success)
    };
    match retained_signal {
        Some(signal) => boxed_tool_output(output.with_sampling_request_signal(signal)),
        None => boxed_tool_output(output),
    }
}


/// Unreadable durable terminal evidence is a different fact from an absent
/// receipt; failures that fall back to "unknown/stale" carry this note so the
/// caller can tell them apart.
fn durable_evidence_note(cause: &str) -> String {
    format!("durable terminal evidence could not be read: {cause}")
}

/// An argument combination refused before any process is polled, written or
/// signalled: nothing ran, so the failure says so instead of unknown effects.
fn argument_refusal(message: &str) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(
        ToolFailureCode::InvalidInput,
        message,
        "write_stdin_arguments",
    ))
}

impl WriteStdinHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            payload,
            source,
            call_id,
            cancellation_token,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let failure_bound = super::nested_failure_return_bound(source.nested_deadline());

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "write_stdin handler received unsupported payload".to_string(),
                ));
            }
        };

        let args: WriteStdinArgs = parse_arguments(&arguments)?;
        if args.recover_streams
            && (!args.chars.is_empty() || args.terminate || args.close_stdin
                || args.acknowledge_only || args.status_only || args.event_filter.is_some()
                || args.record_build_wait_timeout || args.quiet_on_success)
        {
            return Err(argument_refusal(
                "recover_streams is for ordinary polling without input, shutdown, quiet output or observation-only options",
            ));
        }
        if args.record_build_wait_timeout {
            if !matches!(source, ToolCallSource::CodeMode { .. }) {
                return Err(argument_refusal("build wait acknowledgement is internal to Code Mode"));
            }
            let Some(incarnation) = args.incarnation.filter(|_| {
                args.status_only && args.chars.is_empty() && !args.terminate
                    && !args.close_stdin && !args.acknowledge_only && args.event_filter.is_none()
                    && args.yield_time_ms.is_none() && args.wait_for_output.is_none()
                    && args.max_output_tokens.is_none()
            }) else {
                return Err(argument_refusal("build wait acknowledgement requires only an owned handle"));
            };
            let recorded = session.services.unified_exec_manager
                .record_managed_build_wait_timeout(&turn.sub_id, args.session_id, incarnation)
                .await;
            let result = serde_json::json!({
                "status_only": true,
                "build_wait_timeout_recorded": recorded,
            });
            return Ok(boxed_tool_output(
                codex_tools::JsonToolOutput::skipped(result).with_code_mode_failure_as_data(),
            ));
        }
        if args.acknowledge_only
            && (args.chars.is_empty() || args.chars == "\u{3}" || args.close_stdin || args.terminate
                || args.status_only || args.event_filter.is_some()
                || args.wait_for_output == Some(true))
        {
            return Err(argument_refusal(
                "acknowledge_only requires nonempty data (not an interrupt) and cannot be combined with a close, termination, status, or output wait",
            ));
        }
        if args.close_stdin && (!args.chars.is_empty() || args.terminate || args.wait_for_output == Some(true)) {
            return Err(argument_refusal(
                "close_stdin requires empty chars and cannot be combined with terminate or wait_for_output=true; send input separately",
            ));
        }
        if args.status_only {
            if !args.chars.is_empty()
                || args.terminate
                || args.close_stdin
                || args.wait_for_output.is_some()
                || args.yield_time_ms.is_some()
                || args.max_output_tokens.is_some()
                || args.event_filter.is_some()
            {
                return Err(argument_refusal(
                    "status_only is observation-only; omit chars, terminate, close_stdin, wait_for_output, yield_time_ms, max_output_tokens and event_filter",
                ));
            }
            let incarnation = args.incarnation.ok_or_else(|| {
                FunctionCallError::structured(ToolFailure::no_effects(
                    ToolFailureCode::StaleInput,
                    "status_only requires incarnation from the originating session_capabilities",
                ))
            })?;
            let observed = session.services.unified_exec_manager
                .process_status(args.session_id, incarnation)
                .await;
            let observed = if observed.as_ref().map_or(true, |value| value["status"] == "unavailable") {
                match session.retained_process_result(args.session_id, incarnation).await {
                    Ok(Some(receipt)) => Ok(serde_json::json!({
                        "status_only": true, "session_id": args.session_id, "incarnation": incarnation,
                        "status": if receipt["process_exited"] == true { "exited" } else { "uncertain" },
                        "exit_code": receipt["exit_code"],
                        "error": receipt["error"].as_str().map(|error| error.chars().take(1024).collect::<String>()),
                        "completion_provenance": receipt["completion_provenance"],
                        "output_drained": receipt["output_drained"],
                        "output_reference": receipt["output_reference"],
                    })),
                    Ok(None) => observed,
                    // Unreadable evidence is not an absent receipt: keep the
                    // owner's observation and say why history was not consulted.
                    Err(cause) => match observed {
                        Ok(mut value) => {
                            value["durable_evidence_error"] = cause.into();
                            Ok(value)
                        }
                        Err(message) => Err(format!("{message}; {}", durable_evidence_note(&cause))),
                    },
                }
            } else { observed };
            let result = observed
                .map_err(|message| FunctionCallError::structured(ToolFailure::no_effects(
                    ToolFailureCode::StaleInput, message,
                )))?;
            return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))));
        }
        let turn_handoff = matches!(source, ToolCallSource::CodeMode { .. })
            .then(|| turn.tool_call_acceptance.process_handoff());
        if let Some(filter) = &args.event_filter {
            if !args.chars.is_empty() || args.terminate || args.close_stdin || args.wait_for_output.is_some()
                || args.yield_time_ms.is_some() || args.max_output_tokens.is_some()
            {
                return Err(argument_refusal(
                    "event_filter is observation-only; omit chars, terminate, close_stdin, wait_for_output, yield_time_ms and max_output_tokens",
                ));
            }
            filter.validate(self.max_timeout_ms).map_err(|message| argument_refusal(&message))?;
            let incarnation = args.incarnation.ok_or_else(|| FunctionCallError::structured(ToolFailure::no_effects(
                ToolFailureCode::StaleInput,
                "event_filter requires the originating process incarnation",
            )))?;
            let mut durable_error = None;
            if session.services.unified_exec_manager.process_incarnation(args.session_id).await.is_none() {
                match session.retained_process_result(args.session_id, incarnation).await {
                    Ok(Some(receipt)) => {
                        let result = filter.retained_observation(args.session_id, incarnation, &receipt)
                            .map_err(FunctionCallError::RespondToModel)?;
                        return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))));
                    }
                    Ok(None) => {}
                    Err(cause) => durable_error = Some(cause),
                }
            }
            let result = session.services.unified_exec_manager
                .filtered_process_events(
                    args.session_id,
                    incarnation,
                    filter,
                    // Return a timeout result with its cursor before a nested
                    // wrapper deadline drops the call.
                    crate::unified_exec::nested_poll_bound(source.nested_deadline()),
                    turn_handoff,
                )
                .or_cancel(&cancellation_token).await
                ;
            let result = match result {
                Ok(result) => result,
                Err(_) => return Err(stdin_failure(
                    &session, ToolFailureCode::Cancelled,
                    "process event subscription cancelled and closed; process and normal output are unchanged".into(),
                    args.session_id, incarnation, failure_bound,
                ).await),
            }
                .map_err(|message| FunctionCallError::RespondToModel(match &durable_error {
                    Some(cause) => format!("{message}; {}", durable_evidence_note(cause)),
                    None => message,
                }))?;
            return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))));
        }
        let live_incarnation = session
            .services
            .unified_exec_manager
            .process_incarnation(args.session_id)
            .await;
        let mut durable_error = None;
        if live_incarnation.is_none()
            && args.chars.is_empty()
            && !args.terminate
            && !args.close_stdin
            && let Some(incarnation) = args.incarnation
        {
            match session.retained_process_result_with_streams(args.session_id, incarnation, args.recover_streams).await {
                Ok(Some(result)) => return Ok(completed_process_output(result, &args)),
                Ok(None) => {}
                Err(cause) => durable_error = Some(cause),
            }
        }
        // Legacy numeric-only handles are readable history, not live authority.
        // IDs are not reused inside a manager; the creation token additionally
        // prevents persisted values from controlling another runtime's process.
        let incarnation = match args.incarnation {
            Some(incarnation) if live_incarnation == Some(incarnation) => incarnation,
            _ => {
                let mut message = "process handle is stale or lacks its creation identity; supply incarnation from the originating session_capabilities. No process was polled, written, or terminated.".to_string();
                if let Some(cause) = &durable_error {
                    message.push(' ');
                    message.push_str(&durable_evidence_note(cause));
                }
                return Err(FunctionCallError::structured(ToolFailure::no_effects(
                    ToolFailureCode::StaleInput,
                    message,
                )));
            }
        };
        let wait_for_output = args.waits_for_output();
        if args.terminate && !args.chars.is_empty() {
            return Err(argument_refusal(
                "terminate requires empty chars; send input separately",
            ));
        }
        if wait_for_output && !args.chars.is_empty() {
            return Err(argument_refusal(
                "wait_for_output requires empty chars; send input separately",
            ));
        }
        if args.terminate
            && !session
                .services
                .unified_exec_manager
                .terminate_process_for_poll(args.session_id, incarnation)
                .await
        {
            let status = super::bounded_failure_read(
                failure_bound,
                session.services.unified_exec_manager.process_status(args.session_id, incarnation),
            )
            .await
            .ok()
            .and_then(Result::ok);
            let detail = status.as_ref().and_then(|status| status["shutdown_error"].as_str())
                .unwrap_or("process owner did not provide confirmation");
            return Err(stdin_failure(
                &session,
                ToolFailureCode::UncertainEffects,
                format!("shutdown uncertain: {detail}; owner and recovery handles retained; inspect the session before retrying"),
                args.session_id, incarnation, failure_bound,
            ).await);
        }
        let yield_time_ms = owner_wait_yield_time_ms(
            &args.chars,
            args.yield_time_ms,
            matches!(source, ToolCallSource::CodeMode { .. }),
        );
        let passive_wait_started = std::time::Instant::now();
        let mut observed_wall_time = std::time::Duration::ZERO;
        let input_operation = !args.chars.is_empty() || args.close_stdin;
        let mut input_dispatched = false;
        let response = loop {
            let request = WriteStdinRequest {
                process_id: args.session_id,
                input: &args.chars,
                close_stdin: args.close_stdin,
                acknowledge_only: args.acknowledge_only,
                yield_time_ms,
                max_output_tokens: args.max_output_tokens,
                truncation_policy: turn.model_info.truncation_policy.into(),
                // A nested poll must finish inside the runtime's wrapper
                // deadline; the wrapper cancels rather than waits.
                nested_deadline: source.nested_deadline(),
                turn_handoff,
            };
            let manager = &session.services.unified_exec_manager;
            let mut response = if wait_for_output {
                match manager
                    .write_stdin_until_output(request)
                    .or_cancel(&cancellation_token)
                    .await
                {
                    Ok(response) => response,
                    Err(_) => return Err(stdin_failure(
                            &session,
                            ToolFailureCode::Cancelled,
                            "command wait cancelled; process state remains inspectable".to_string(),
                            args.session_id, incarnation, failure_bound,
                        ).await),
                }
            } else if input_operation {
                let (response, dispatched) = manager
                    .write_stdin_interaction(request, &cancellation_token)
                    .await;
                input_dispatched = dispatched;
                response
            } else {
                manager.write_stdin(request).await
            };
            if let Ok(output) = &mut response {
                observed_wall_time = observed_wall_time.saturating_add(output.wall_time);
                output.wall_time = observed_wall_time;
            }
            if !wait_for_output
                || turn_handoff.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                || response.as_ref().map_or(true, |output| {
                    output.process_exited
                        || !output.raw_output.is_empty()
                        || !output.pending_deferred_completions.is_empty()
                        || nested_return_margin_reached(
                            source.nested_deadline(),
                            std::time::Instant::now(),
                        )
                })
            {
                break response;
            }
        };
        use crate::unified_exec::UnifiedExecError;
        let response = match (failure_bound, response) {
            (Some(bound), Err(UnifiedExecError::ProcessFailedWithOutput { mut output, .. })) => {
                // The manager returned the original observation, possibly
                // after acknowledging bytes. Its registered watcher owns
                // terminal ledger and cumulative artifact publication.
                output.max_output_tokens = args.max_output_tokens;
                output.truncation_policy = turn.model_info.truncation_policy.into();
                output.quiet_on_success = args.quiet_on_success && args.chars.is_empty() && !args.terminate;
                if wait_for_output {
                    output.wall_time = passive_wait_started.elapsed();
                }
                if output.process_id.is_none() {
                    let _ = super::bounded_failure_read(Some(bound), async {
                        if let Some(cwd) = session.services.command_execution
                            .process_local_cwd(args.session_id, incarnation).await
                        {
                            super::exec_command::attach_missing_rg_path_advisory(
                                &mut output, &cwd, &turn,
                            ).await;
                        }
                    }).await;
                } else {
                    output.raw_output_artifact.get_or_insert_with(|| {
                        crate::tools::command_output_artifact::RawOutputArtifact::pending(
                            turn.config.codex_home.as_path(), &session.thread_id.to_string(),
                        )
                    });
                }
                super::retain_nested_failure_output(&mut output, &session, &turn, &call_id, false);
                if (!input_operation || input_dispatched)
                    && (!args.chars.is_empty() || output.process_id.is_some())
                    && !publish_failure_interaction(&session, &turn, bound, TerminalInteractionEvent {
                        call_id: output.event_call_id.clone(),
                        process_id: output.process_id.unwrap_or(args.session_id).to_string(),
                        stdin: args.chars.clone(),
                    }).await
                {
                    super::append_failure_notice(&mut output, unconfirmed_interaction_publication().into());
                }
                return Ok(boxed_tool_output(*output));
            }
            (Some(bound), Err(UnifiedExecError::ToolHistoryPersistence {
                mut message, output, event_call_id, ..
            })) => {
                if input_dispatched
                    && !args.chars.is_empty()
                    && let Some(call_id) = event_call_id
                    && !publish_failure_interaction(&session, &turn, bound, TerminalInteractionEvent {
                        call_id,
                        process_id: args.session_id.to_string(),
                        stdin: args.chars.clone(),
                    }).await
                {
                    message.push('\n');
                    message.push_str(unconfirmed_interaction_publication());
                }
                return Err(FunctionCallError::Fatal(
                    super::preserve_durability_failure_output(message, output, &session, &turn, Some(&call_id))
                        .await,
                ));
            }
            (_, response) => response,
        };
        if let Err(crate::unified_exec::UnifiedExecError::ToolHistoryPersistence {
            event_call_id: Some(call_id),
            ..
        }) = &response
            && input_dispatched
            && !args.chars.is_empty()
        {
            session
                .send_event(
                    turn.as_ref(),
                    EventMsg::TerminalInteraction(TerminalInteractionEvent {
                        call_id: call_id.clone(),
                        process_id: args.session_id.to_string(),
                        stdin: args.chars.clone(),
                    }),
                )
                .await;
        }
        let mut unreadable_history = None;
        let response = match response {
            Err(crate::unified_exec::UnifiedExecError::UnknownProcessId { process_id })
                if args.chars.is_empty() && !args.terminate && !args.close_stdin =>
            {
                match super::bounded_failure_read(
                    failure_bound,
                    session.retained_process_result_with_streams(process_id, incarnation, args.recover_streams),
                )
                .await
                {
                    Ok(Ok(Some(result))) => return Ok(completed_process_output(result, &args)),
                    Ok(Ok(None)) => {}
                    Ok(Err(cause)) => unreadable_history = Some(cause),
                    Err(_) => unreadable_history = Some("nested handback deadline; receipt availability is unknown".into()),
                }
                Err(crate::unified_exec::UnifiedExecError::UnknownProcessId { process_id })
            }
            Err(crate::unified_exec::UnifiedExecError::ProcessFailedWithOutput {
                mut output,
                ..
            }) => {
                output.max_output_tokens = args.max_output_tokens;
                output.truncation_policy = turn.model_info.truncation_policy.into();
                Ok(*output)
            }
            other => other,
        };
        let mut response = match response {
            Ok(response) => response,
            Err(crate::unified_exec::UnifiedExecError::ToolHistoryPersistence {
                message,
                output,
                ..
            }) => {
                return Err(FunctionCallError::Fatal(
                    super::preserve_durability_failure_output(
                        message,
                        output,
                        &session,
                        &turn,
                        None,
                    )
                    .await,
                ));
            }
            Err(err @ crate::unified_exec::UnifiedExecError::StdinClosed) => {
                return Err(stdin_failure(
                    &session,
                    ToolFailureCode::InvalidInput,
                    format!("write_stdin failed: {err}"),
                    args.session_id, incarnation, failure_bound,
                ).await);
            }
            Err(err) => {
                let mut message = format!("write_stdin failed: {err}");
                if let Some(cause) = &unreadable_history {
                    message.push_str("; ");
                    message.push_str(&durable_evidence_note(cause));
                }
                return Err(stdin_failure(
                    &session,
                    ToolFailureCode::UncertainEffects,
                    message,
                    args.session_id, incarnation, failure_bound,
                ).await);
            }
        };

        if wait_for_output {
            // A passive wait may span several manager observation windows.
            // Report the entire owner wait, never just its final window.
            response.wall_time = passive_wait_started.elapsed();
        }

        if args.terminate || input_operation {
            // Proof describes only the originating successful validation, not
            // a later control request that raced completion.
            response.validation_receipt_id = None;
            response.criterion_evidence = None;
        }
        if args.recover_streams {
            response.recover_terminal_streams();
        }

        if response.process_id.is_none()
            && let Some(cwd) = session.services.command_execution
                .process_local_cwd(args.session_id, incarnation).await
        {
            super::exec_command::attach_missing_rg_path_advisory(&mut response, &cwd, &turn)
                .await;
        }

        if let Some(running) = session
            .services
            .command_execution
            .running_process(args.session_id)
            .await
            && response.session_capabilities.as_ref()
                .is_some_and(|capabilities| capabilities.incarnation == running.incarnation)
        {
            if let Some(cwd) = running.key.local_cwd() {
                super::exec_command::attach_hidden_rg_directory_advisory(
                    &mut response,
                    &cwd,
                    &turn,
                    &session.services.git_workspace,
                )
                .await;
            }
            let artifact = response
                .raw_output_artifact
                .clone()
                .unwrap_or_else(|| running.artifact.clone());
            response.raw_output_artifact = Some(artifact.clone());
            session
                .services
                .command_execution
                .update_running_artifact(args.session_id, running.incarnation, artifact)
                .await;
            if response.process_id.is_none() {
                session
                    .services
                    .command_execution
                    .finish_running_process_with_execution_id(
                        args.session_id,
                        running.execution_id,
                        &running.parent_tool_execution_id,
                        response.exit_code,
                    )
                    .await;
            }
        }

        // A passive poll remains visible while the process has a live handle.
        // An attempted input stays visible even if the child exits, but a
        // recovery-only receipt must not echo an interaction that never ran.
        if (!input_operation || input_dispatched)
            && (!args.chars.is_empty() || response.process_id.is_some())
        {
            let process_id = response.process_id.unwrap_or(args.session_id);
            let interaction = TerminalInteractionEvent {
                call_id: response.event_call_id.clone(),
                process_id: process_id.to_string(),
                stdin: args.chars.clone(),
            };
            session
                .send_event(turn.as_ref(), EventMsg::TerminalInteraction(interaction))
                .await;
        }

        // Presentation is per receipt, not a change to the process or its streams.
        response.quiet_on_success =
            args.quiet_on_success && args.chars.is_empty() && !args.terminate;
        response
            .prepare_recovery_artifact(
                turn.config.codex_home.as_path(),
                &session.thread_id.to_string(),
            )
            .await;
        Ok(boxed_tool_output(response))
    }
}

/// Transfer the original publication, not the input operation. Dropping this
/// waiter cannot interrupt an accepted rollout write or replay stdin. The
/// session's commit barrier retains publication ahead of turn terminalization.
async fn publish_failure_interaction(
    session: &Arc<crate::session::Session>,
    turn: &Arc<crate::session::turn_context::TurnContext>,
    bound: tokio::time::Instant,
    interaction: TerminalInteractionEvent,
) -> bool {
    let commit = session.retain_tool_dispatch_commit();
    let tasks = session.terminal_tasks.clone();
    let session = Arc::clone(session);
    let turn = Arc::clone(turn);
    let publication = tasks.spawn(async move {
        let _commit = commit;
        session.send_event(&turn, EventMsg::TerminalInteraction(interaction)).await;
    });
    matches!(tokio::time::timeout_at(bound, publication).await, Ok(Ok(())))
}

fn unconfirmed_interaction_publication() -> &'static str {
    "Terminal interaction event publication was not confirmed before handback. This says nothing about input delivery; do not resend input."
}

async fn stdin_failure(
    session: &crate::session::Session,
    code: ToolFailureCode,
    message: String,
    session_id: u32,
    incarnation: uuid::Uuid,
    bound: Option<tokio::time::Instant>,
) -> FunctionCallError {
    let mut failure = ToolFailure::new(code, message);
    if code == ToolFailureCode::InvalidInput {
        failure.effects = codex_protocol::tool_failure::ToolEffectsState::None;
    }
    let observed = super::bounded_failure_read(
        bound,
        session.services.unified_exec_manager.process_output_reference(session_id, incarnation),
    )
    .await;
    let mut reference = match observed {
        Ok(Some(reference)) => reference,
        Ok(None) => crate::tools::command_output_artifact::RawOutputArtifact::output_reference(None),
        Err(_) => {
            let mut reference = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(None);
            reference["retrieval_availability"] = "unknown".into();
            reference["observation_error"] = "process capture metadata was not observed before nested handback".into();
            reference
        }
    };
    reference["owner_thread_id"] = session.thread_id.to_string().into();
    failure.details = Some(serde_json::json!({"output_reference": reference}));
    failure.live_operations.push(ToolOperationHandle::process_collection(session_id, incarnation));
    failure.safe_next_actions.push(
        "Use the originating handle with empty chars to inspect/collect the existing operation; do not resend input or launch a replacement command. A retired handle is not proof of rollback.".into(),
    );
    FunctionCallError::structured(failure)
}

fn nested_return_margin_reached(
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    // The manager already ended observation early enough to return a handle.
    // Do not consume its transport headroom by entering another empty wait.
    deadline.is_some_and(|deadline| {
        deadline.saturating_duration_since(now) <= crate::unified_exec::NESTED_POLL_MARGIN
    })
}

fn owner_wait_yield_time_ms(
    chars: &str,
    requested_yield_time_ms: Option<u64>,
    nested: bool,
) -> u64 {
    if chars.is_empty() {
        // Omitted deadlines favor unattended waits. The process manager permits
        // a short empty poll only when output is pending; otherwise it floors
        // the requested wait at five seconds.
        // A nested poll must still return before its code-mode cell yields.
        requested_yield_time_ms.unwrap_or(if nested {
            u64::try_from(crate::tools::code_mode::NESTED_DEFAULT_POLL.as_millis())
                .unwrap_or(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
        } else {
            DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS
        })
    } else {
        requested_yield_time_ms.unwrap_or_else(super::default_write_stdin_yield_time_ms)
    }
}

impl CoreToolRuntime for WriteStdinHandler {
    fn waits_for_runtime_cancellation(&self) -> bool {
        // Preserve bounded observation cleanup and its recovery receipt. This
        // does not terminate the existing process or resend an interaction.
        true
    }

    fn controls_process(&self, payload: &ToolPayload) -> bool {
        let ToolPayload::Function { arguments } = payload else {
            return false;
        };
        serde_json::from_str::<WriteStdinArgs>(arguments)
            .is_ok_and(|args| args.terminate && args.chars.is_empty())
    }

    fn permits_shared_workspace_observation(&self, payload: &ToolPayload) -> bool {
        let ToolPayload::Function { arguments } = payload else {
            return false;
        };
        serde_json::from_str::<WriteStdinArgs>(arguments)
            .is_ok_and(|args| args.chars.is_empty() && !args.terminate && !args.close_stdin)
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        _payload: &ToolPayload,
    ) -> Option<HookToolName> {
        None
    }

    fn pre_tool_use_payload(&self, _invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        // `write_stdin` is transport for an existing exec session. Empty writes
        // are background polls, and non-empty writes continue a command that
        // already ran PreToolUse as Bash, so do not emit a second pre hook here.
        None
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Function { .. }).then(HookToolName::exec_command)
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        // A `write_stdin` poll can observe final completion for the original
        // `exec_command`; emit that command's matching Bash PostToolUse.
        post_unified_exec_tool_use_payload(invocation, result)
    }
}

