//! Launching the native process for an admitted request.

use codex_command_analysis::command_search::rg_record_scope;
use codex_protocol::error::CodexErr;
use codex_tools::ToolName;
use codex_utils_path_uri::PathUri;
use crate::session::turn_context::TurnContext;
use crate::tools::context::BoundSearch;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::unified_exec::UnifiedExecRequest as UnifiedExecToolRequest;
use crate::tools::runtimes::unified_exec::UnifiedExecRuntime;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::tools::tool_dispatch_trace::mark_exec_process_spawned;
use crate::turn_timing::TurnLocalPhase;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::LaunchedProcess;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use std::collections::HashMap;
use std::sync::Arc;
use crate::unified_exec::process_manager::launch_approval::resolve_launch_approval;

impl UnifiedExecProcessManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open_session_with_exec_env(
        &self,
        process_id: u32,
        command: Vec<String>,
        cwd: &PathUri,
        env: HashMap<String, String>,
        tty: bool,
        pipe_stdin: bool,
        raw_output_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
        direct_launch: Option<(&TurnContext, &[String])>,
    ) -> Result<LaunchedProcess, ToolError> {
        let setup_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("launch_setup");
        let setup_timing = active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state())
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::ExecutorReadinessWait));
        // Only direct launches carry this turn. Use the final argv and
        // prepared environment, including any executable pinning or config.
        let attributable = !tty && !pipe_stdin
            && direct_launch.is_some_and(|(_, argv)| argv.get(1..) == command.get(1..));
        let search_scope = if attributable {
            let configured = codex_utils_pty::environment_receipt::prepared_environment_value(
                &env, "RIPGREP_CONFIG_PATH",
            ).is_some_and(|value| !value.is_empty());
            rg_record_scope(&command, configured)
        } else {
            None
        };
        drop(setup_timing);
        drop(setup_phase);
        self.open_session_with_prepared_exec_env(
            process_id,
            &command,
            cwd,
            &env,
            tty,
            pipe_stdin,
            raw_output_artifact,
            pending_spawns,
        )
        .await
        .map(|process| {
            let bound = attributable.then(|| {
                BoundSearch::bind(&command, search_scope, &process.environment_receipt()?).map(Arc::new)
            }).flatten();
            if let Some(scope) = &bound {
                let _ = process.result_scope.set(Arc::clone(scope));
            }
            (process, bound)
        })
        .map_err(|err| ToolError::Codex(CodexErr::Io(std::io::Error::other(err))))
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_session_with_prepared_exec_env(
        &self,
        process_id: u32,
        command: &[String],
        cwd: &PathUri,
        env: &HashMap<String, String>,
        tty: bool,
        pipe_stdin: bool,
        raw_output_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
    ) -> Result<Arc<UnifiedExecProcess>, UnifiedExecError> {
        let spawn_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("process_spawn");
        if let Some(dispatch) = active_tool_dispatch_timing()
            && let Some(timing) = dispatch.turn_timing_state()
            && timing.runtime_async_observations_enabled()
        {
            let effective_env = env.iter().collect::<std::collections::BTreeMap<_, _>>();
            let command = codex_conversation::operation_history::digest(serde_json::json!({
                "command":command, "cwd":cwd, "environment":effective_env,
                "tty":tty, "pipe_stdin":pipe_stdin}));
            // This sample precedes spawn but is not a durability gate.
            timing.observe_runtime_queued("command_prepared", &dispatch.execution_id().0,
                serde_json::json!({"command_sha256":command,
                    "process_handle":process_id,
                    "identity_scope":"prepared_host_command_arguments_cwd_and_environment",
                    "input_state_complete":false}));
        }
        let spawn_timing = active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state())
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::ExecutorReadinessWait));

        let native_cwd = cwd
            .to_abs_path()
            .map_err(|_| UnifiedExecError::ForeignPath {
                path: cwd.clone(),
            })?;

        let (program, args) = command
            .split_first()
            .ok_or(UnifiedExecError::MissingCommandLine)?;
        // Only the native spawn below can launch the command.
        pending_spawns.mark_launch_attempted();
        let spawn_result = codex_utils_pty::NativeLaunch {
            program,
            args,
            cwd: native_cwd.as_path(),
            env,
            terminal: tty.then(codex_utils_pty::TerminalSize::default),
            pipe_stdin,
        }
        .spawn()
        .await;
        let spawned = spawn_result.map_err(|error| {
            if let Some(cause) = error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                .find(|io| {
                    io.raw_os_error()
                        == Some(windows_sys::Win32::Foundation::ERROR_FILENAME_EXCED_RANGE as i32)
                })
            {
                return UnifiedExecError::LaunchInputRefused {
                    message: format!(
                        "Windows could not launch the process: {cause}. Shorten the command line or paths before trying again."
                    ),
                    kind: "windows_launch_length",
                };
            }
            if let Some(kind) = codex_utils_pty::creation_error_kind(&error) {
                return UnifiedExecError::CreateProcess {
                    message: error.to_string(),
                    refusal: Some(kind),
                };
            }
            UnifiedExecError::create_process(error.to_string())
        })?;
        mark_exec_process_spawned();
        drop(spawn_timing);
        drop(spawn_phase);
        let process = UnifiedExecProcess::from_spawned(
            spawned,
            tty,
            raw_output_artifact,
            pending_spawns,
        )
        .await?;
        if let Some(timeout) = pending_spawns.runtime_timeout_ms {
            self.start_runtime_deadline(process_id, &process, timeout);
        }
        Ok(process)
    }

    pub(in crate::unified_exec) async fn open_session_after_approval(
        &self,
        request: &mut ExecCommandRequest,
        cwd: PathUri,
        context: &UnifiedExecContext,
        mut pending_spawns: PendingSpawnRegistration,
    ) -> Result<LaunchedProcess, UnifiedExecError> {
        // Use the same environment as preflight and the attempt fingerprint.
        let env = std::mem::take(&mut request.effective_environment);
        pending_spawns.runtime_timeout_ms = request.runtime_timeout_ms;
        let mut runtime = UnifiedExecRuntime::new_with_pending_spawns(self, pending_spawns);

        let (exec_approval_requirement, approved_powershell_direct_argv) =
            resolve_launch_approval(request, context, &env).await;
        std::mem::take(&mut request.cargo_commands)
            .seed(&env, &exec_approval_requirement, context).await;
        let req = UnifiedExecToolRequest {
            command: request.command.clone(),
            cargo_build: request.cargo_build,
            command_for_approval: request.command_for_safety.clone(),
            shell_wrapper_is_owned: request.shell_wrapper_is_owned,
            ends_with_search: request.ends_with_search.is_some(),

            normalization_cwd: request.normalization_cwd.clone(),

            approved_powershell_direct_argv,
            raw_output_artifact: request.raw_output_artifact.clone().with_command_origin(
                &context.session.thread_id.to_string(), &context.call_id,
            ),
            hook_command: request.hook_command.clone(),
            process_id: request.process_id,
            cwd,
            turn_environment: request.turn_environment.clone(),
            env,
            explicit_env_overrides: context.explicit_env_overrides(),
            command_env_names: context.env_overrides.keys().cloned().collect(),
            tty: request.tty,
            pipe_stdin: request.pipe_stdin,
            justification: request.justification.clone(),
            exec_approval_requirement,
        };
        let tool_ctx = ToolCtx {
            session: context.session.clone(),
            turn: context.turn.clone(),
            call_id: context.call_id.clone(),
            tool_name: ToolName::plain("exec_command"),
        };
        ToolOrchestrator::run(
            &mut runtime,
            &req,
            &tool_ctx,
            &context.turn,
        )
            .await
            .map_err(|err| match err {
                ToolError::Denied(message) => UnifiedExecError::PermissionDenied { message },
                ToolError::ApprovalRefused(failure) => UnifiedExecError::ApprovalRefused(failure),
                ToolError::Codex(CodexErr::Io(error))
                    if error.get_ref().is_some_and(<dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<UnifiedExecError>) =>
                {
                    match error.into_inner().and_then(|source| source.downcast::<UnifiedExecError>().ok()) {
                        Some(error) => *error,
                        None => UnifiedExecError::process_failed("native launch evidence became unavailable".into()),
                    }
                }
                other => UnifiedExecError::create_process(format!("{other:?}")),
            })
    }
}
