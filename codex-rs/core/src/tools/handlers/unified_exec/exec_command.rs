//! Coordinates one exec_command call: handler registration plus the ordered launch.

use std::path::Path;
use std::sync::Arc;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::command_not_started;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::rewrite_function_command_invocation;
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

mod attempt_identity;
mod diagnostics;
mod hook_input;
mod launch_analysis;
mod launch_failure;
mod launch_result;
mod nested_failure;
mod observed_receipt;
mod permissions;
mod request;
mod sandbox_denial;
mod validation_reservation;

use attempt_identity::attempt_context;
use attempt_identity::identify_attempt;
use hook_input::ExecCommandHookArgs;
use hook_input::exec_command_hook_input;
use launch_analysis::LaunchAnalysis;
use launch_analysis::LaunchDecision;
use launch_analysis::analyze_launch;
use launch_result::LaunchedCommand;
use launch_result::settle_launch;
use permissions::resolve_permissions;
use request::resolve_request;
use validation_reservation::reserve_validation;

#[derive(Clone, Copy)]
pub(crate) struct ExecCommandHandlerOptions {
    pub(crate) allow_login_shell: bool,
    pub(crate) allow_escalated_sandbox_permissions: bool,
}

pub struct ExecCommandHandler {
    options: ExecCommandHandlerOptions,
}

impl Default for ExecCommandHandler {
    fn default() -> Self {
        Self {
            options: ExecCommandHandlerOptions {
                allow_login_shell: false,
                allow_escalated_sandbox_permissions: false,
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
            self.options.allow_escalated_sandbox_permissions,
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
        let allow_native_analysis = crate::tools::parallel::native_workspace_analysis_cwd(
            &invocation.step_context, &invocation.payload,
        ).is_some();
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
                return Err(command_argument_refusal(
                    "exec_command handler received unsupported payload".to_string(),
                ));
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
        let (site, args) = resolve_request(
            &arguments, nested, allow_native_analysis, &step_context, &cancellation_token,
        ).await?;
        context.env_overrides.clone_from(&args.env);
        let quiet_on_success = args.quiet_on_success;
        let mut analysis = match analyze_launch(&context, &site, args, nested).await? {
            LaunchDecision::Launch(analysis) => analysis,
            LaunchDecision::Refused(refusal) => return Ok(refusal),
        };
        let hook_command = analysis.command_invocation.display_command();

        let (yield_time_ms, nested_search_window) =
            analysis.args.observation_window(nested, analysis.search_no_match_eligible);

        // Preserve explicit caps for retention as well as display. Code mode
        // reapplies the original argument when projecting the result; inflating
        // it here could hide a reduction from prepare_recovery_artifact.
        let max_output_tokens = analysis.args.max_output_tokens.or_else(|| {
            crate::tools::shell_output_summary::source_read_output_budget(&hook_command)
        });

        let additional_permissions = analysis.args.additional_permissions.take();
        let permissions = resolve_permissions(
            &context, &site, analysis.args.sandbox_permissions, additional_permissions,
        ).await?;
        let attempt_context = attempt_context(&turn, &analysis, &permissions);
        if let Some(validation) = analysis.validation.as_mut() {
            validation.execution_context = Some(crate::validation::ValidationExecutionContext {
                environment_id: site.turn_environment.environment_id.clone(),
                cwd: site.policy_cwd().map(Path::to_path_buf),
                command: analysis.resolved_command.command.clone(),
                environment_fingerprint: attempt_context.environment_hash.clone(),
            });
        }
        drop(preparation_phase);
        let attempt = identify_attempt(&context, &site, &tracker, &analysis, &attempt_context).await;
        if let Some(key) = &attempt.managed_build_wait_key
            && let Some(refusal) = manager.managed_build_wait_refusal(key).await
        {
            return Err(FunctionCallError::structured(refusal));
        }
        let _suite_permit = match reserve_validation(
            &context, &site, &analysis, &attempt_context, attempt.workspace_identity.as_deref(),
        ).await {
            Ok(permit) => permit,
            Err(refusal) => return Ok(refusal),
        };
        let LaunchAnalysis {
            args,
            effective_environment,
            mut repair_notice,
            command_invocation,
            invocation_changed,
            resolved_command,
            shell_wrapper_is_owned,
            validation,
            validation_launch,
            ..
        } = *analysis;
        let command = resolved_command.command;
        let safety_command = resolved_command.safety_command;
        let ExecCommandArgs { tty, pipe_stdin, stall_timeout_ms, justification, prefix_rule, .. } = args;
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
        let process_id_reservation = manager
            .reserve_process_id()
            .await
            .map_err(|error| command_not_started(error.to_string()))?;
        let process_id = process_id_reservation.process_id();
        let validation_targets = if !shell_wrapper_is_owned && !tty && !pipe_stdin
            && turn.full_suite_budget.compilation_evidence_inputs(
                &crate::validation_task::reservation_owner(&session, &turn, &call_id),
            ).is_some()
        {
            Some(crate::validation_task::native_validation_targets(&session, &turn).await)
        } else { None };
        let mut validation_owner =
            crate::validation_task::ExecValidationOwner::Direct(validation_targets);
        let layout_probe = if !shell_wrapper_is_owned && !tty && !pipe_stdin {
            crate::tools::source_path_repair::completion::begin_probe(
                &turn, site.native_cwd.as_path(), &command,
            ).await
        } else {
            None
        };
        let exact = !invocation_changed && !shell_wrapper_is_owned && !tty && !pipe_stdin
            && context.env_overrides.is_empty() && command == safety_command;
        if let ToolCallSource::CodeMode { cell_id, .. } = &context.source
            && let Some(ledger) = turn.extension_data.get::<codex_verification::ledger::Ledger>()
        {
            ledger.bind(cell_id, &call_id, &command, &site.cwd.inferred_native_path_string(), exact);
        }
        crate::tools::reruns::launching(
            &session, &call_id, &command, site.native_cwd.as_path(), &effective_environment, exact,
        ).await;
        let exec_result = manager
            .exec_command(
                ExecCommandRequest {
                    effective_environment,
                    validation: validation.clone(),
                    command,
                    command_for_safety: safety_command,
                    attempt_key: attempt.key,
                    managed_build_wait_key: attempt.managed_build_wait_key,
                    raw_output_artifact: raw_output_artifact.clone(),
                    shell_wrapper_is_owned,
                    hook_command: hook_command.clone(),
                    process_id,
                    yield_time_ms,
                    stall_timeout_ms,
                    max_output_tokens,
                    cwd: site.cwd.clone(),

                    normalization_cwd: Some(site.native_cwd.as_path().to_path_buf()),
                    turn_environment: site.turn_environment.clone(),
                    tty,
                    pipe_stdin,
                    sandbox_permissions: permissions.effective.sandbox_permissions,
                    additional_permissions: permissions.additional_permissions,
                    additional_permissions_uri: permissions.additional_permissions_uri,
                    additional_permissions_preapproved: permissions.effective
                        .permissions_preapproved,
                    justification,
                    prefix_rule,
                    validation_launch,
                },
                process_id_reservation,
                &context,
                &cancellation_token,
                &mut validation_owner,
            )
            .await;
        settle_launch(
            LaunchedCommand {
                context: &context,
                site: &site,
                tracker: &tracker,
                command_invocation,
                hook_command,
                validation,
                process_id,
                raw_output_artifact,
                repair_notice,
                quiet_on_success,
                max_output_tokens,
                nested_search_window,
            },
            exec_result,
            validation_owner,
            layout_probe,
        ).await
    }
}

impl CoreToolRuntime for ExecCommandHandler {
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
                "exec_command",
                "cmd",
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
