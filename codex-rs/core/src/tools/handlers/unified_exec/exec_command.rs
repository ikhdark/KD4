//! Coordinates one exec_command call: handler registration plus the ordered launch.

use std::sync::Arc;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::call_not_started;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::rewrite_function_command_invocation;
use crate::tools::handlers::unsupported_payload;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecProcessManager;
use codex_otel::SessionTelemetry;
use codex_otel::TOOL_CALL_UNIFIED_EXEC_METRIC;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use super::super::shell_spec::CommandToolOptions;
use super::super::shell_spec::create_exec_command_tool_for_policy;
use super::ExecCommandArgs;
use super::ExecCommandEnvironmentArgs;
use super::post_unified_exec_tool_use_payload;
use crate::tools::handlers::workspace::edits_during_run;
use crate::tools::handlers::workspace::failed_on_others;

mod attempt_identity;
mod build_listing;
mod diagnostics;
mod hook_input;
mod launch_analysis;
mod launch_failure;
mod launch_result;
mod nested_failure;
mod observed_receipt;
mod policy_refusal;
mod request;

use attempt_identity::attempt_context;
use attempt_identity::identify_attempt;
use hook_input::ExecCommandHookArgs;
use hook_input::exec_command_hook_input;
use launch_analysis::LaunchAnalysis;
use launch_analysis::LaunchDecision;
use launch_analysis::analyze_launch;
use launch_result::LaunchedCommand;
pub(in crate::tools::handlers::unified_exec) use observed_receipt::note_command_log;
use launch_result::settle_launch;
use request::resolve_request;

#[derive(Clone, Copy)]
pub(crate) struct ExecCommandHandlerOptions {
    pub(crate) allow_login_shell: bool,
    pub(crate) offer_approval_hints: bool,
}

pub struct ExecCommandHandler {
    options: ExecCommandHandlerOptions,
}

impl Default for ExecCommandHandler {
    fn default() -> Self {
        Self {
            options: ExecCommandHandlerOptions {
                allow_login_shell: false,
                offer_approval_hints: false,
            },
        }
    }
}

impl ExecCommandHandler {
    pub(crate) fn new(options: ExecCommandHandlerOptions) -> Self {
        Self { options }
    }
}

impl ToolExecutor<ToolInvocation> for ExecCommandHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_exec_command_tool_for_policy(
            CommandToolOptions {
                allow_login_shell: self.options.allow_login_shell,
            },
            self.options.offer_approval_hints,
        )
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            let result = codex_shell_command::PowershellAnalysisScope::default()
                .scope(self.handle_call(invocation)).await;
            tracing::info!(event.name = "codex.unified_exec.handler_elapsed", tool = "exec_command",
                end_to_end_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                transport_success = result.is_ok(), endpoint = "handler_return",
                "handler elapsed includes setup and finalization; distinct from observation wall_time");
            result
        })
    }
}

impl ExecCommandHandler {
    pub(crate) async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let preparation_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_handler_preparation");
        let call = invocation.clone();
        let ToolInvocation {
            session,
            step_context,
            tracker,
            call_id,
            cancellation_token,
            source,
            payload,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(command_argument_refusal(unsupported_payload("exec_command")));
            }
        };

        let manager: &UnifiedExecProcessManager = &session.services.unified_exec_manager;
        let nested = matches!(source, ToolCallSource::CodeMode { .. });
        let mut context = UnifiedExecContext::with_tracker(
            session.clone(),
            turn.clone(),
            call_id.clone(),
            tracker.clone(),
            source,
        );
        let (site, args) = resolve_request(&arguments, &step_context, &cancellation_token).await?;
        context.env_overrides.clone_from(&args.env);
        let analysis = match analyze_launch(&context, &site, args, nested).await? {
            LaunchDecision::Launch(analysis) => analysis,
            LaunchDecision::Refused(refusal) => return Ok(refusal),
        };
        let hook_command = analysis.command_invocation.display_command();
        session.services.agents_md_manager.note_workdir(&turn.config, &step_context.environments, &site.native_cwd);

        let (yield_time_ms, nested_search_window) =
            analysis.args.observation_window(nested, analysis.search_no_match_eligible);

        // Preserve explicit caps for retention as well as display. Code mode
        // reapplies the original argument when projecting the result; inflating
        // it here could hide a reduction from prepare_recovery_artifact.
        let max_output_tokens = analysis.args.max_output_tokens.or_else(|| {
            crate::tools::shell_output_summary::source_read_output_budget(&hook_command)
        });

        let attempt_context = attempt_context(&turn, &analysis);
        drop(preparation_phase);
        let attempt = identify_attempt(&context, &site, &tracker, &analysis, &attempt_context).await;
        if let Some(key) = &attempt.managed_build_wait_key
            && let Some((session_id, incarnation)) = manager.equal_managed_build(key).await
        {
            return super::WriteStdinHandler::default().join_build(call, session_id, incarnation).await;
        }
        // Only a build that stands alone: nothing else of the call is lost with it.
        if analysis.contents.single_work().is_some_and(|found| found.class.only_compiles())
            && let Some(missing) = crate::tools::source_graph::before_build(&session, site.native_cwd.as_path()).await
        {
            let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::Failed,
                missing["note"].as_str().unwrap_or_default(),
            );
            failure.details = Some(missing);
            return Err(FunctionCallError::structured(failure));
        }
        let LaunchAnalysis {
            args,
            effective_environment,
            mut repair_notice,
            command_invocation,
            invocation_changed,
            resolved_command,
            shell_wrapper_is_owned,
            contents,
            checks,
            ends_with_search,
            ..
        } = *analysis;
        let command = resolved_command.command;
        let safety_command = resolved_command.safety_command;
        let ExecCommandArgs {
            tty, pipe_stdin, stall_timeout_ms, runtime_timeout_ms, kept_server,
            justification, prefix_rule, ..
        } = args;
        // Carry only an in-memory target through launch. The output task
        // materializes durable storage only after output exceeds the inline
        // projection threshold, so process startup never waits on artifact
        // creation, fsync, directory sync, or retention enforcement.
        let raw_output_artifact = crate::tools::command_output_artifact::RawOutputArtifact::pending(
            turn.config.codex_home.as_path(),
            &session.thread_id.to_string(),
        );
        emit_unified_exec_tty_metric(&turn.session_telemetry, tty);
        if let Some(notice) = manager
            .duplicate_running_command_notice(&session.services.command_execution, &attempt.key)
            .await
        {
            super::append_notice(&mut repair_notice, "\n", notice);
        }
        if kept_server.is_some() && (!nested || tty || pipe_stdin) {
            const INVALID_SERVER: &str = "keep_server requires a noninteractive Code Mode command";
            return Err(command_argument_refusal(INVALID_SERVER.into()));
        }
        let process_id_reservation = manager
            .reserve_process_id()
            .await
            .map_err(|error| call_not_started(error.to_string()))?;
        let process_id = process_id_reservation.process_id();
        let _kept_server_launch = if let Some(server) = kept_server {
            use crate::unified_exec::process_inventory::KeptServerAdmission;
            match manager
                .reserve_kept_server(process_id, server, &arguments, &cancellation_token)
                .await
                .map_err(call_not_started)?
            {
                KeptServerAdmission::Launch(guard) => Some(guard),
                KeptServerAdmission::Existing(result) => {
                    return Ok(crate::tools::context::boxed_tool_output(
                        codex_tools::JsonToolOutput::with_success(result, Some(true)),
                    ));
                }
            }
        } else {
            None
        };
        let layout_probe = if !shell_wrapper_is_owned && !tty && !pipe_stdin {
            crate::tools::source_path_repair::completion::begin_probe(
                &turn, site.native_cwd.as_path(), &command,
            ).await
        } else {
            None
        };
        let exact = !invocation_changed && !shell_wrapper_is_owned && !tty && !pipe_stdin
            && context.env_overrides.is_empty() && command == safety_command;
        let expected_case = if let ToolCallSource::CodeMode { cell_id, .. } = &context.source
            && let Some(ledger) = turn.extension_data.get::<codex_verification::ledger::Ledger>()
        {
            ledger.bind(
                cell_id, &call_id, &command, &site.cwd.inferred_native_path_string(), exact,
                (
                    &attempt_context.approval_policy,
                    &attempt_context.runtime,
                    &attempt_context.input,
                    &attempt_context.environment_hash,
                ),
            );
            ledger.expected_case(cell_id, &call_id)
        } else {
            None
        };
        crate::session::candidate::may_continue_work(&turn);
        crate::tools::command_edits::launching(&tracker, &call_id, &contents, &hook_command, site.native_cwd.as_path()).await;
        let edited = tracker.lock().await.behavior_edits().into_keys().collect();
        crate::tools::runs::launching(
            &session, &call_id, (&arguments, site.native_cwd.as_path()), &effective_environment, edited, expected_case,
        ).await;
        if exact {
            crate::tools::reruns::launching(
                &session, &call_id, &contents, &command, site.native_cwd.as_path(), &effective_environment,
            );
        }
        let build = crate::unified_exec::process_manager::checkout_build::Launch::of(
            &context, &site.turn_environment, site.native_cwd.as_path(), &contents, &hook_command,
        ).await;
        let cargo_build = codex_command_analysis::launch::cargo_build(
            &contents, site.native_cwd.as_path(), &effective_environment,
        ).await;
        let cargo_commands = crate::unified_exec::process_manager::build_seeding::CargoCommands::of(
            &contents, site.native_cwd.as_path(), &hook_command,
        );
        if let Some(notice) = build_listing::notice(&session, &turn, &site.turn_environment, &hook_command).await {
            super::append_notice(&mut repair_notice, "\n", notice);
        }
        failed_on_others::launching(&session, &call_id, &hook_command, site.native_cwd.as_path(), &contents);
        if let Some(checks) = checks.as_ref().filter(|checks| checks.has_checks()) {
            crate::tools::check_history::launching(&session, turn.config.codex_home.as_path(), crate::tools::check_history::Launching {
                call_id: &call_id,
                command: crate::unified_exec::process_inventory::command_preview(&hook_command),
                checks,
                contents: &contents,
                cwd: site.native_cwd.as_path(),
                env: &context.env_overrides,
                nested,
            }).await;
            edits_during_run::launched(&turn, &call_id, edits_during_run::Run {
                preview: crate::unified_exec::process_inventory::command_preview(&hook_command),
                contents,
                cwd: site.native_cwd.as_path().to_path_buf(),
                environment: effective_environment.clone(),
            }).await;
        }
        let exec_result = manager
            .exec_command(
                ExecCommandRequest {
                    effective_environment,
                    checks,
                    cargo_build,
                    command,
                    command_for_safety: safety_command,
                    attempt_key: attempt.key,
                    managed_build_wait_key: attempt.managed_build_wait_key,
                    raw_output_artifact: raw_output_artifact.clone(),
                    shell_wrapper_is_owned,
                    ends_with_search,
                    hook_command: hook_command.clone(),
                    process_id,
                    yield_time_ms,
                    stall_timeout_ms,
                    runtime_timeout_ms,
                    max_output_tokens,
                    cargo_commands,
                    cwd: site.cwd.clone(),

                    normalization_cwd: site.native_cwd.as_path().to_path_buf(),
                    turn_environment: site.turn_environment.clone(),
                    tty,
                    pipe_stdin,
                    justification,
                    prefix_rule,
                },
                process_id_reservation,
                build,
                &context,
                &cancellation_token,
            )
            .await;
        settle_launch(
            LaunchedCommand {
                context: &context,
                site: &site,
                tracker: &tracker,
                command_invocation,
                hook_command,
                process_id,
                raw_output_artifact,
                repair_notice,
                nested_search_window,
            },
            exec_result,
            layout_probe,
        ).await
    }
}

impl CoreToolRuntime for ExecCommandHandler {
    fn check_arguments(&self, arguments: &str) -> Option<Result<(), codex_protocol::tool_failure::ToolFailure>> {
        Some(crate::tools::handlers::decoded_by::<super::arguments::ExecCommandArgs>(arguments))
    }

    fn prepares_during_workspace_baseline(&self) -> bool {
        true
    }

    fn is_native_command(&self) -> bool {
        true
    }

    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::NestedRuntime
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn owns_unified_exec_processes(&self) -> bool {
        true
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
    ) -> Option<HookToolName> {
        super::unified_exec_hook_name(payload)
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let tool_name = self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?;
        let tool_input = exec_command_hook_input(&invocation.payload)?;
        Some(PreToolUsePayload { tool_name, tool_input })
    }

    /// Resolves `workdir` against the ready local environment, as in `handle_call`.
    /// If readiness or resolution is unavailable the hook keeps the host cwd.
    fn pre_tool_use_cwd(&self, invocation: &ToolInvocation) -> Option<codex_utils_path_uri::PathUri> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let args: ExecCommandEnvironmentArgs = parse_arguments(arguments).ok()?;
        let environment = crate::tools::handlers::resolve_tool_environment(
            &invocation.step_context.environments,
        )
        .ok()??;
        args.resolve_cwd(environment.cwd()).ok()
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        super::unified_exec_hook_name(&invocation.payload)
    }

    fn with_updated_hook_input(
        &self,
        mut invocation: ToolInvocation,
        updated_input: serde_json::Value,
    ) -> Result<ToolInvocation, FunctionCallError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(FunctionCallError::RespondToModel(
                "hook input rewrite received unsupported exec_command payload".to_string(),
            ));
        };
        let args: ExecCommandHookArgs = parse_arguments(&arguments)?;
        let command_invocation = args.command_invocation()?;
        invocation.payload = ToolPayload::Function {
            arguments: rewrite_function_command_invocation(
                &arguments,
                &command_invocation,
                &updated_input,
            )?,
        };
        Ok(invocation)
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        post_unified_exec_tool_use_payload(
            invocation,
            result,
            exec_command_hook_input(&invocation.payload),
        )
    }
}

fn emit_unified_exec_tty_metric(session_telemetry: &SessionTelemetry, tty: bool) {
    session_telemetry.counter(
        TOOL_CALL_UNIFIED_EXEC_METRIC,
        /*inc*/ 1,
        &[("tty", if tty { "true" } else { "false" })],
    );
}
