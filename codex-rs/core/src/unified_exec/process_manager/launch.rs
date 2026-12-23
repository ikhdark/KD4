use codex_command_analysis::command_search::rg_record_scope;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::error::SandboxErr;
use codex_sandboxing::SandboxCommand;
use codex_tools::ToolName;
use codex_utils_path_uri::PathUri;
use crate::exec_env::CODEX_THREAD_ID_ENV_VAR;
use crate::exec_env::create_env;
use crate::exec_env::inject_permission_profile_env;
use crate::exec_policy::ExecApprovalRequest;
use crate::sandboxing::ExecOptions;
use crate::sandboxing::ExecRequest;
use crate::session::turn_context::TurnContext;
use crate::tools::context::BoundSearch;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::prove_noprofile_powershell_direct_argv_async;
use crate::tools::runtimes::unified_exec::UnifiedExecRequest as UnifiedExecToolRequest;
use crate::tools::runtimes::unified_exec::UnifiedExecRuntime;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::same_exec_authorization_envelope;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::tools::tool_dispatch_trace::mark_exec_process_spawned;
use crate::turn_timing::TurnLocalPhase;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::LaunchedProcess;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::SpawnLifecycleHandle;
use crate::unified_exec::process::UnifiedExecProcess;
use std::collections::HashMap;
use std::sync::Arc;

const UNIFIED_EXEC_ENV: [(&str, &str); 11] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    // Python ignores the locale variables on Windows and encodes piped stdio
    // with the ANSI code page; characters outside it raise UnicodeEncodeError.
    ("PYTHONUTF8", "1"),
    ("COLORTERM", ""),
    ("PAGER", UNIFIED_EXEC_PAGER),
    ("GIT_PAGER", UNIFIED_EXEC_PAGER),
    ("GH_PAGER", UNIFIED_EXEC_PAGER),
    ("CODEX_CI", "1"),
];

#[cfg(windows)]
// `more.com` interprets text and rewrites line endings. Copy the byte stream so
// pager-using commands preserve the same output as the Unix `cat` default.
// Encode `[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())`
// as UTF-16LE Base64 to avoid different quoting rules in cmd.exe and Git's sh.
const UNIFIED_EXEC_PAGER: &str = "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand WwBDAG8AbgBzAG8AbABlAF0AOgA6AE8AcABlAG4AUwB0AGEAbgBkAGEAcgBkAEkAbgBwAHUAdAAoACkALgBDAG8AcAB5AFQAbwAoAFsAQwBvAG4AcwBvAGwAZQBdADoAOgBPAHAAZQBuAFMAdABhAG4AZABhAHIAZABPAHUAdABwAHUAdAAoACkAKQA=";
#[cfg(not(windows))]
const UNIFIED_EXEC_PAGER: &str = "cat";

fn apply_unified_exec_env(
    mut env: HashMap<String, String>,
    policy: &ShellEnvironmentPolicy,
) -> HashMap<String, String> {
    if policy.inherit != ShellEnvironmentPolicyInherit::All {
        return env;
    }

    for (key, value) in UNIFIED_EXEC_ENV {
        if env
            .keys()
            .any(|existing_key| existing_key.eq_ignore_ascii_case(key))
            || policy.exclude.iter().any(|pattern| pattern.matches(key))
            || (!policy.include_only.is_empty()
                && !policy
                    .include_only
                    .iter()
                    .any(|pattern| pattern.matches(key)))
        {
            continue;
        }
        env.insert(key.to_string(), value.to_string());
    }
    env
}

fn build_unified_exec_environment(
    context: &UnifiedExecContext,
) -> HashMap<String, String> {
    let mut env = create_env(
        &context.turn.config.permissions.shell_environment_policy,
        /*thread_id*/ None,
    );
    context.apply_env_overrides(&mut env);
    if cfg!(windows) {
        env.retain(|name, _| !name.eq_ignore_ascii_case(CODEX_THREAD_ID_ENV_VAR));
    }
    env.insert(
        CODEX_THREAD_ID_ENV_VAR.to_string(),
        context.session.thread_id.to_string(),
    );
    let active_permission_profile = context.turn.config.permissions.active_permission_profile();
    inject_permission_profile_env(&mut env, active_permission_profile.as_ref());
    apply_unified_exec_env(
        env,
        &context.turn.config.permissions.shell_environment_policy,
    )
}

impl UnifiedExecProcessManager {
    pub(crate) fn effective_environment(
        &self,
        context: &UnifiedExecContext,
    ) -> HashMap<String, String> {
        build_unified_exec_environment(context)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open_session_with_exec_env(
        &self,
        process_id: u32,
        command: SandboxCommand,
        options: ExecOptions,
        attempt: &SandboxAttempt<'_>,
        tty: bool,
        pipe_stdin: bool,
        spawn_lifecycle: SpawnLifecycleHandle,
        raw_output_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
        direct_launch: Option<(&TurnContext, &[String])>,
    ) -> Result<LaunchedProcess, ToolError> {
        let setup_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("sandbox_setup");
        let setup_timing = active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state())
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::ExecutorReadinessWait));
        let request = attempt.env_for(command, options).await.map_err(ToolError::Codex)?;
        // Only direct launches carry this turn. Use the final argv and
        // prepared environment, including any executable pinning or config.
        let attributable = cfg!(windows) && !tty && !pipe_stdin && request.arg0.is_none()
            && direct_launch.is_some_and(|(_, argv)| argv.get(1..) == request.command.get(1..));
        let search_scope = if attributable {
            let configured = codex_utils_pty::environment_receipt::prepared_environment_value(
                &request.env, "RIPGREP_CONFIG_PATH",
            ).is_some_and(|value| !value.is_empty());
            rg_record_scope(&request.command, configured)
        } else {
            None
        };
        let cargo_probe = if let Some((turn, _)) = direct_launch
            && !tty && !pipe_stdin && request.arg0.is_none()
            && let Ok(cwd) = request.cwd.to_abs_path()
        {
            crate::tools::source_path_repair::completion::begin_cargo_probe(
                turn, cwd.as_path(), &request.command, &request.env,
            ).await
        } else {
            None
        };
        drop(setup_timing);
        drop(setup_phase);
        self.open_session_with_prepared_exec_env(
            process_id,
            &request,
            tty,
            pipe_stdin,
            spawn_lifecycle,
            raw_output_artifact,
            pending_spawns,
        )
        .await
        .inspect(|process| process.attach_cargo_reconciliation_probe(cargo_probe))
        .map(|process| {
            let bound = attributable.then(|| {
                BoundSearch::bind(&request.command, search_scope, &process.environment_receipt()?).map(Arc::new)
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
        request: &ExecRequest,
        tty: bool,
        pipe_stdin: bool,
        mut spawn_lifecycle: SpawnLifecycleHandle,
        raw_output_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
        pending_spawns: &PendingSpawnRegistration,
    ) -> Result<Arc<UnifiedExecProcess>, UnifiedExecError> {
        let spawn_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("process_spawn");
        if let Some(dispatch) = active_tool_dispatch_timing()
            && let Some(timing) = dispatch.turn_timing_state()
            && timing.runtime_async_observations_enabled()
        {
            let effective_env = request.env.iter().collect::<std::collections::BTreeMap<_, _>>();
            let command = codex_conversation::operation_history::digest(serde_json::json!({
                "command":request.command, "cwd":request.cwd, "environment":effective_env,
                "arg0":request.arg0, "tty":tty, "pipe_stdin":pipe_stdin}));
            let configuration = codex_conversation::operation_history::digest(serde_json::json!({
                "permissions":request.permission_profile,
                "workspace_roots":request.windows_sandbox_workspace_roots}));
            // This sample precedes spawn but is not a durability gate.
            timing.observe_runtime_queued("command_prepared", &dispatch.execution_id().0,
                serde_json::json!({"command_sha256":command, "configuration_sha256":configuration,
                    "process_handle":process_id,
                    "identity_scope":"prepared_host_command_arguments_cwd_environment_and_policy",
                    "input_state_complete":false}));
        }
        let spawn_timing = active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state())
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::ExecutorReadinessWait));
        let inherited_fds = spawn_lifecycle.inherited_fds();

        // TODO(anp): Keep PathUri through the local PTY/process launch boundary.
        let native_cwd = request
            .cwd
            .to_abs_path()
            .map_err(|_| UnifiedExecError::ForeignPath {
                path: request.cwd.clone(),
            })?;

        let (program, args) = request
            .command
            .split_first()
            .ok_or(UnifiedExecError::MissingCommandLine)?;
        // Only the native spawn below can launch the command.
        pending_spawns.mark_launch_attempted();
        let spawn_result = if tty {
            codex_utils_pty::pty::spawn_process_with_inherited_fds(
                program,
                args,
                native_cwd.as_path(),
                &request.env,
                &request.arg0,
                codex_utils_pty::TerminalSize::default(),
                &inherited_fds,
            )
            .await
        } else if pipe_stdin {
            codex_utils_pty::pipe::spawn_process_with_inherited_fds(
                program,
                args,
                native_cwd.as_path(),
                &request.env,
                &request.arg0,
                &inherited_fds,
            )
            .await
        } else {
            codex_utils_pty::pipe::spawn_process_no_stdin_with_inherited_fds(
                program,
                args,
                native_cwd.as_path(),
                &request.env,
                &request.arg0,
                &inherited_fds,
            )
            .await
        };
        let spawned = spawn_result.map_err(|error| {
            #[cfg(windows)]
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
            #[cfg(windows)]
            if let Some(refusal) = error.downcast_ref::<codex_utils_pty::pipe::PipeSpawnError>() {
                return UnifiedExecError::CreateProcess {
                    message: error.to_string(),
                    refusal: Some(refusal.0.kind()),
                };
            }
            #[cfg(windows)]
            if let Some(refusal) = error.downcast_ref::<codex_utils_pty::pty::ConPtySpawnError>() {
                return UnifiedExecError::CreateProcess {
                    message: error.to_string(),
                    refusal: Some(refusal.0.kind()),
                };
            }
            UnifiedExecError::create_process(error.to_string())
        })?;
        spawn_lifecycle.after_spawn();
        mark_exec_process_spawned();
        drop(spawn_timing);
        drop(spawn_phase);
        UnifiedExecProcess::from_spawned(
            spawned,
            spawn_lifecycle,
            raw_output_artifact,
            pending_spawns,
        )
        .await
    }

    pub(in crate::unified_exec) async fn open_session_with_sandbox(
        &self,
        request: &mut ExecCommandRequest,
        cwd: PathUri,
        context: &UnifiedExecContext,
        pending_spawns: PendingSpawnRegistration,
    ) -> Result<LaunchedProcess, UnifiedExecError> {
        // Use the same environment as preflight and the attempt fingerprint.
        let env = std::mem::take(&mut request.effective_environment);
        let mut orchestrator = ToolOrchestrator::new();
        let mut runtime = UnifiedExecRuntime::new_with_pending_spawns(self, pending_spawns);

        let direct_argv_analysis = async {
            if request.shell_wrapper_is_owned {
                match request.normalization_cwd.as_ref() {
                    Some(cwd) => {
                        prove_noprofile_powershell_direct_argv_async(
                            &request.command_for_safety,
                            cwd,
                            &env,
                        )
                        .await
                    }
                    None => None,
                }
            } else {
                None
            }
        };

        let canonical_approval = async {
            let proven_direct_argv = direct_argv_analysis.await;
            let canonical_exec_approval_requirement =
                if let Some(proof) = proven_direct_argv.as_ref() {
                    Some(
                        context
                            .session
                            .services
                            .exec_policy
                            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                                command: proof.command_for_policy(),
                                command_for_safety: None,
                                execution_context: request.normalization_cwd.as_deref().map(|cwd| (cwd, &env)),
                                approval_policy: context.turn.approval_policy.value(),
                                permission_profile: crate::tools::sandboxing::command_permission_profile(&context.turn),
                                windows_sandbox_level: WindowsSandboxLevel::Disabled,
                                sandbox_permissions: if request.additional_permissions_preapproved {
                                    crate::sandboxing::SandboxPermissions::UseDefault
                                } else {
                                    request.sandbox_permissions
                                },
                                prefix_rule: None,
                            })
                            .await,
                    )
                } else {
                    None
                };
            (proven_direct_argv, canonical_exec_approval_requirement)
        };
        let exec_approval_request = ExecApprovalRequest {
            command: &request.command,
            command_for_safety: Some(&request.command_for_safety),
            execution_context: request.normalization_cwd.as_deref().map(|cwd| (cwd, &env)),
            approval_policy: context.turn.approval_policy.value(),
            permission_profile: crate::tools::sandboxing::command_permission_profile(&context.turn),
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
            sandbox_permissions: if request.additional_permissions_preapproved {
                crate::sandboxing::SandboxPermissions::UseDefault
            } else {
                request.sandbox_permissions
            },
            prefix_rule: request.prefix_rule.clone(),
        };
        let original_approval = async {
            if request.shell_wrapper_is_owned {
                context
                    .session
                    .services
                    .exec_policy
                    .create_exec_approval_requirement_for_command(exec_approval_request)
                    .await
            } else {
                context
                    .session
                    .services
                    .exec_policy
                    .create_exec_approval_requirement_for_direct_argv(exec_approval_request)
                    .await
            }
        };
        // The canonical policy still depends on the direct-argv proof. Only
        // the independent original command policy runs alongside that chain.
        let (
            (proven_direct_argv, canonical_exec_approval_requirement),
            mut exec_approval_requirement,
        ) = tokio::join!(canonical_approval, original_approval);

        // An argv safelist cannot prove a command trustworthy when its loader,
        // configuration or executable search path is supplied by the caller.
        if !context.env_overrides.is_empty()
            && context.turn.approval_policy.value()
                == codex_protocol::protocol::AskForApproval::UnlessTrusted
            && matches!(
                exec_approval_requirement,
                crate::tools::sandboxing::ExecApprovalRequirement::Skip { .. }
            )
        {
            exec_approval_requirement = crate::tools::sandboxing::ExecApprovalRequirement::NeedsApproval {
                reason: Some("Command-scoped environment overrides require approval under the untrusted-command policy.".into()),
                proposed_execpolicy_amendment: None,
            };
        }

        let approved_powershell_direct_argv = if let (Some(proof), Some(canonical_requirement)) =
            (proven_direct_argv, canonical_exec_approval_requirement)
            && same_exec_authorization_envelope(&exec_approval_requirement, &canonical_requirement)
            && let Some(cwd) = request.normalization_cwd.as_ref()
            && let Some(command) =
                proof.into_command_for_state(&request.command_for_safety, cwd, &env)
        {
            Some(command)
        } else {
            None
        };
        let req = UnifiedExecToolRequest {
            command: request.command.clone(),
            command_for_approval: request.command_for_safety.clone(),
            shell_wrapper_is_owned: request.shell_wrapper_is_owned,

            normalization_cwd: request.normalization_cwd.clone(),

            approved_powershell_direct_argv,
            raw_output_artifact: request.raw_output_artifact.clone(),
            hook_command: request.hook_command.clone(),
            process_id: request.process_id,
            cwd,
            turn_environment: request.turn_environment.clone(),
            env,
            explicit_env_overrides: context.explicit_env_overrides(),
            has_command_env_overrides: !context.env_overrides.is_empty(),
            tty: request.tty,
            pipe_stdin: request.pipe_stdin,
            sandbox_permissions: request.sandbox_permissions,
            additional_permissions: request.additional_permissions.clone(),
            additional_permissions_uri: request.additional_permissions_uri.clone(),
            justification: request.justification.clone(),
            exec_approval_requirement,
        };
        let tool_ctx = ToolCtx {
            session: context.session.clone(),
            turn: context.turn.clone(),
            call_id: context.call_id.clone(),
            tool_name: ToolName::plain("exec_command"),
        };
        orchestrator
            .run(
                &mut runtime,
                &req,
                &tool_ctx,
                &context.turn,
                context.turn.approval_policy.value(),
            )
            .await
            .map(|result| result.output)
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
                ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { output, .. })) => {
                    let output = *output;
                    let message = if output.aggregated_output.text.is_empty() {
                        let exit_code = output.exit_code;
                        format!("Process exited with code {exit_code}")
                    } else {
                        output.aggregated_output.text.clone()
                    };
                    UnifiedExecError::sandbox_denied(message, output)
                }
                other => UnifiedExecError::create_process(format!("{other:?}")),
            })
    }
}
