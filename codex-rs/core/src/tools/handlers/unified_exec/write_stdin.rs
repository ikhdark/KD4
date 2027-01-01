//! Coordinates one write_stdin call: arguments, handler registration, the dispatch loop.

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
use crate::unified_exec::process_manager::ProcessTerminationError;
use crate::unified_exec::process_manager::interaction::WriteStdinRequest;
use codex_async_utils::OrCancelExt;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use std::sync::Arc;

use super::super::shell_spec::create_write_stdin_tool_with_max_timeout;
use super::post_unified_exec_tool_use_payload;

mod build_wait;
pub(crate) use build_wait::is_build_wait_acknowledgement;
mod event_subscription;
mod handle_authority;
mod interaction_event;
mod outcome;
mod receipt;
mod retained_receipt;
mod status;

use build_wait::acknowledge_build_wait;
use event_subscription::SubscriptionLimits;
use event_subscription::subscribe_events;
use handle_authority::HandleAuthority;
use handle_authority::authorize_handle;
use handle_authority::fill_incarnation;
use outcome::DispatchedInteraction;
use outcome::InteractionOutcome;
use outcome::settle_outcome;
use outcome::stdin_failure;
use receipt::finish_receipt;
use status::observe_status;
use crate::tools::handlers::unified_exec::observation_window::owner_wait_yield_time_ms;
use crate::tools::handlers::unsupported_payload;

const ACKNOWLEDGE_ONLY_CONFLICT: &str =
    "acknowledge_only requires nonempty data and cannot be combined with a close, termination, status, or output wait";
const CLOSE_STDIN_CONFLICT: &str =
    "close_stdin requires empty chars and cannot be combined with terminate or wait_for_output=true; send input separately";
const TERMINATE_WITH_INPUT: &str = "terminate requires empty chars; send input separately";
const WAIT_FOR_OUTPUT_WITH_INPUT: &str =
    "wait_for_output requires empty chars; send input separately";
const RECOVER_STREAMS_CONFLICT: &str =
    "recover_streams is for ordinary polling without input, shutdown or observation-only options";

const JOINED_BUILD: &str =
    "No second build was started: this is the equal build that this request already runs, on the same sources.";
const SHUTDOWN_OWNER_UNAVAILABLE: &str =
    "No shutdown was dispatched: this incarnation no longer has a live owner.";

fn shutdown_uncertain(detail: impl std::fmt::Display) -> String {
    format!("shutdown uncertain: {detail}; inspect the existing session before retrying")
}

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
    fn intent(&self) -> codex_code_mode::interaction::InteractionIntent {
        codex_code_mode::interaction::InteractionIntent {
            passive: codex_code_mode::interaction::is_passive(&self.chars, self.terminate, self.close_stdin),
            explicit_wait: self.wait_for_output,
            has_yield: self.yield_time_ms.is_some(),
        }
    }

    fn has_interaction_options(&self) -> bool {
        !self.chars.is_empty()
            || self.terminate
            || self.close_stdin
            || self.acknowledge_only
            || self.wait_for_output.is_some()
            || self.yield_time_ms.is_some()
            || self.max_output_tokens.is_some()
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
        Self::new(MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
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
            let result = self.handle_call(invocation, None).await;
            tracing::info!(event.name = "codex.unified_exec.handler_elapsed", tool = "write_stdin",
                end_to_end_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                transport_success = result.is_ok(), endpoint = "handler_return",
                "handler elapsed includes queueing and finalization; distinct from observation wall_time");
            result
        })
    }
}

/// An argument combination refused before any process is polled, written or
/// signalled: nothing ran, so the failure says so instead of unknown effects.
fn argument_refusal(message: &str) -> FunctionCallError {
    crate::tools::handlers::argument_refusal(message, "write_stdin_arguments")
}

impl WriteStdinHandler {
    /// Answers a build call with the equal build that this request already started.
    pub(super) async fn join_build(
        &self,
        mut call: ToolInvocation,
        session_id: u32,
        incarnation: uuid::Uuid,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let handle = codex_protocol::tool_failure::ToolOperationHandle::process_collection(session_id, incarnation);
        call.payload = ToolPayload::Function { arguments: handle.arguments["arguments"].to_string() };
        self.handle_call(call, Some(JOINED_BUILD)).await
    }

    async fn handle_call(
        &self,
        invocation: ToolInvocation,
        notice: Option<&str>,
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
                return Err(FunctionCallError::RespondToModel(unsupported_payload("manage_process/interact")));
            }
        };

        let mut args: WriteStdinArgs = parse_arguments(&arguments)?;
        fill_incarnation(&session, &mut args).await;
        if args.recover_streams
            && (!args.intent().passive
                || args.acknowledge_only || args.status_only || args.event_filter.is_some()
                || args.record_build_wait_timeout)
        {
            return Err(argument_refusal(RECOVER_STREAMS_CONFLICT));
        }
        if args.record_build_wait_timeout {
            return acknowledge_build_wait(&session, &turn, &source, &args).await;
        }
        if args.acknowledge_only
            && (args.chars.is_empty() || args.close_stdin || args.terminate
                || args.status_only || args.event_filter.is_some()
                || args.wait_for_output == Some(true))
        {
            return Err(argument_refusal(ACKNOWLEDGE_ONLY_CONFLICT));
        }
        if args.close_stdin && (!args.chars.is_empty() || args.terminate || args.wait_for_output == Some(true)) {
            return Err(argument_refusal(CLOSE_STDIN_CONFLICT));
        }
        if args.status_only {
            return observe_status(&session, &args).await;
        }
        let turn_handoff = matches!(source, ToolCallSource::CodeMode { .. })
            .then(|| turn.tool_call_acceptance.process_handoff());
        if let Some(filter) = &args.event_filter {
            return subscribe_events(&session, &args, filter, SubscriptionLimits {
                max_timeout_ms: self.max_timeout_ms,
                nested_deadline: source.nested_deadline(),
                failure_bound,
                turn_handoff,
                cancellation: &cancellation_token,
            }).await;
        }
        let (incarnation, launch_turn_id) = match authorize_handle(&session, &args, failure_bound).await? {
            HandleAuthority::Live { incarnation, launch_turn_id } => (incarnation, launch_turn_id),
            HandleAuthority::Finished(receipt) => return Ok(receipt),
        };
        let wait_for_output = args.intent().waits_for_output();
        if args.terminate && !args.chars.is_empty() {
            return Err(argument_refusal(TERMINATE_WITH_INPUT));
        }
        if wait_for_output && !args.chars.is_empty() {
            return Err(argument_refusal(WAIT_FOR_OUTPUT_WITH_INPUT));
        }
        if args.terminate {
            match session.services.unified_exec_manager
                .terminate_process_for_poll(args.session_id, incarnation).await
            {
                Ok(()) => {}
                Err(ProcessTerminationError::Unavailable) => {
                    return Err(stdin_failure(
                        &session,
                        ToolFailureCode::StaleInput,
                        SHUTDOWN_OWNER_UNAVAILABLE.into(),
                        args.session_id,
                        incarnation,
                        failure_bound,
                    ).await);
                }
                Err(ProcessTerminationError::Unconfirmed(error)) => {
                    return Err(stdin_failure(
                        &session,
                        ToolFailureCode::UncertainEffects,
                        shutdown_uncertain(error),
                        args.session_id, incarnation, failure_bound,
                    ).await);
                }
            }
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
                until_exit: args.intent().passive && args.wait_for_output == Some(false),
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
                        || crate::unified_exec::UnifiedExecProcessManager::nested_output_wait_exhausted(
                            source.nested_deadline(),
                        )
                })
            {
                break response;
            }
        };
        // Ctrl-C and end of input stop a program. They show nothing of it.
        let uses_program = args.chars.chars().any(|char| !matches!(char, '\u{3}' | '\u{4}' | '\u{1a}'));
        if input_dispatched && uses_program && let Ok(output) = &response {
            crate::tools::runs::received_input(&session, &output.event_call_id).await;
        }
        if let Ok(output) = &response && !output.process_exited {
            crate::tools::runs::printed(&session, &output.event_call_id, &output.raw_output).await;
        }
        let interaction = DispatchedInteraction {
            session: &session,
            turn: &turn,
            call_id: &call_id,
            args: &args,
            incarnation,
            launch_turn_id,
            wait_for_output,
            passive_wait_started,
            input_operation,
            input_dispatched,
            failure_bound,
        };
        match settle_outcome(&interaction, response).await? {
            InteractionOutcome::Response(mut response) => {
                if let Some(notice) = notice {
                    super::append_notice(&mut response.repair_notice, "\n", notice);
                }
                Ok(finish_receipt(&interaction, *response).await)
            }
            InteractionOutcome::Finished(receipt) => Ok(receipt),
        }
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
            .is_ok_and(|args| args.intent().passive)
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
        super::unified_exec_hook_name(&invocation.payload)
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        // A poll can complete the launch. Its transport arguments are never
        // command input; only the original process result can supply that.
        post_unified_exec_tool_use_payload(invocation, result, None)
    }
}
