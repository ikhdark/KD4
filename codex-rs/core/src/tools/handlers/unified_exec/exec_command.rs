use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::maybe_emit_implicit_skill_invocation;
use crate::sandboxing::SandboxPermissions;
use crate::session::turn_context::TurnContext;
use crate::shell::Shell;
use crate::shell::ShellType;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::command_execution::CompletionApplyResult;
use crate::tools::command_output_artifact::create_raw_output_artifact;
use crate::tools::command_output_artifact::replace_raw_output_artifact;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::allows_inline_sandbox_approval;
use crate::tools::handlers::apply_granted_turn_permissions_uri;
use crate::tools::handlers::apply_patch::intercept_apply_patch;
use crate::tools::handlers::before_launch;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::command_not_started;
use crate::tools::handlers::command_preflight::preflight_invocation_for_kd4_runtime;
use crate::tools::handlers::command_search::missing_rg_path_advisory_with_cancellation;
use crate::tools::handlers::command_search::rg_search_no_match_eligible;
use crate::tools::handlers::command_shape::CommandInvocation;
use crate::tools::handlers::command_shape::powershell_script_failure_advisory;
use crate::tools::handlers::normalize_and_validate_additional_permissions_uri;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::parse_arguments_with_base_path;
use crate::tools::handlers::rewrite_function_command_invocation;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::ManagedBuildWaitKey;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::generate_chunk_id;
use crate::validation::ValidationClassification;
use crate::validation::classify_validation_invocations;
use codex_features::Feature;
use codex_otel::SessionTelemetry;
use codex_otel::TOOL_CALL_UNIFIED_EXEC_METRIC;
use codex_sandboxing::SandboxType;
use codex_sandboxing::SandboxablePreference;
use codex_sandboxing::select_initial;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_path_uri::PathConvention;
use serde::Deserialize;

use super::super::shell::validation_environment_hash;
use super::super::shell_spec::CommandToolOptions;
use super::super::shell_spec::create_exec_command_tool_for_policy;
use super::ExecCommandArgs;
use super::ExecCommandEnvironmentArgs;
use super::get_command;
use super::post_unified_exec_tool_use_payload;

async fn get_command_async(
    args: ExecCommandArgs,
    session: &crate::session::Session,
    environment: &crate::session::turn_context::TurnEnvironment,
    allow_login_shell: bool,
    environment_is_remote: bool,
) -> Result<(ExecCommandArgs, super::ResolvedCommand), FunctionCallError> {
    if args.command_invocation().is_argv() {
        let resolved = get_command(&args, None, allow_login_shell, environment_is_remote)
            .map_err(command_argument_refusal)?;
        return Ok((args, resolved));
    }
    let shell = session
        .shell_for_environment(environment)
        .await
        .map_err(|error| command_not_started(error.to_string()))?;
    crate::tools::run_blocking_command_analysis(move || {
        get_command(&args, Some(shell.as_ref()), allow_login_shell, environment_is_remote)
            .map(|resolved| (args, resolved))
    })
    .await
    .map_err(|error| {
        command_not_started(format!("shell discovery worker failed: {error}"))
    })?
    .map_err(command_argument_refusal)
}

// Match an authenticated repository runner, never an executable/display
// substring. Opaque shell sequences are not the same managed invocation.
fn is_managed_build(
    invocation: &CommandInvocation,
    shell: Option<ShellType>,
    cwd: &Path,
) -> bool {
    use codex_shell_command::validation::standalone_argv;
    use codex_shell_command::validation::standalone_powershell_argv;

    let argv;
    let (program, args) = match invocation {
        CommandInvocation::Argv { program, args } => (program, args.as_slice()),
        CommandInvocation::Script(script) if shell == Some(ShellType::Cmd) => return false,
        CommandInvocation::Script(script) => {
            argv = if shell == Some(ShellType::PowerShell) {
                standalone_powershell_argv(script)
            } else {
                standalone_argv(script)
            };
            let Some((program, args)) = argv.as_ref().and_then(|argv| argv.split_first()) else {
                return false;
            };
            (program, args)
        }
        CommandInvocation::PowerShellScript(script) => {
            argv = standalone_powershell_argv(script);
            let Some((program, args)) = argv.as_ref().and_then(|argv| argv.split_first()) else {
                return false;
            };
            (program, args)
        }
    };
    crate::validation::repository_runners(cwd).iter().any(|runner| {
        runner.admission_runner.as_deref() == Some("rust_build_status")
            && runner.matches(program, args)
    })
}

#[derive(Debug, Deserialize)]
struct ExecCommandHookArgs {
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    script_body: Option<String>,
}

impl ExecCommandHookArgs {
    fn command_invocation(&self) -> Result<CommandInvocation, FunctionCallError> {
        CommandInvocation::from_parts(
            "exec_command",
            "cmd",
            self.cmd.as_deref(),
            self.kind.as_deref(),
            self.program.as_deref(),
            self.args.as_deref(),
            self.script_body.as_deref(),
        )
    }
}

pub(super) fn exec_command_hook_input(arguments: &str) -> Option<serde_json::Value> {
    let args = parse_arguments::<ExecCommandHookArgs>(arguments).ok()?;
    let mut input = args.command_invocation().ok()?.hook_input();
    if !args.env.is_empty() {
        input["env"] = serde_json::to_value(args.env).ok()?;
    }
    Some(input)
}

#[derive(Clone, Copy)]
pub(crate) struct ExecCommandHandlerOptions {
    pub(crate) allow_login_shell: bool,
    pub(crate) allow_escalated_sandbox_permissions: bool,
    pub(crate) exec_permission_approvals_enabled: bool,
    pub(crate) include_environment_id: bool,
    pub(crate) include_shell_parameter: bool,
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
                exec_permission_approvals_enabled: false,
                include_environment_id: false,
                include_shell_parameter: true,
            },
        }
    }
}

impl ExecCommandHandler {
    pub(crate) fn new(options: ExecCommandHandlerOptions) -> Self {
        Self { options }
    }
}

pub(super) fn validate_and_consume_remote_shell(
    args: &mut ExecCommandArgs,
    remote_shell: Option<&Shell>,
    environment_id: &str,
) -> Result<(), String> {
    let Some(requested_shell) = args.shell.take() else {
        return Ok(());
    };
    let Some(remote_shell) = remote_shell else {
        return Err(format!(
            "environment `{environment_id}` does not report a shell"
        ));
    };
    if requested_shell != remote_shell.shell_path.to_string_lossy() {
        return Err(format!(
            "environment `{environment_id}` only supports its reported shell executable `{}`; alternate remote executables are not supported",
            remote_shell.shell_path.display()
        ));
    }
    Ok(())
}

pub(super) fn attach_powershell_failure_advisory(
    response: &mut ExecCommandToolOutput,
    shell_type: Option<ShellType>,
    is_powershell_script: bool,
) {
    if response.process_id.is_some() {
        return;
    }

    let advisory = {
        let output = String::from_utf8_lossy(&response.raw_output);
        powershell_script_failure_advisory(
            shell_type,
            response.exit_code,
            is_powershell_script,
            output.as_ref(),
        )
    };
    if let Some(advisory) = advisory {
        response.repair_notice = Some(match response.repair_notice.take() {
            Some(repair_notice) => format!("{repair_notice}\n\n{advisory}"),
            None => advisory.to_string(),
        });
    }
}

/// Lists only host directories, so the caller passes a native local cwd.
pub(super) async fn attach_missing_rg_path_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
) {
    // Raw command output is untrusted: an apparent rg error can name any host
    // path. Match read_file's policy before probing for diagnostic suggestions.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return;
    }
    const RG_ERROR: &[u8] = b"rg: ";
    if response.process_id.is_some()
        || response
            .repair_notice
            .as_deref()
            .is_some_and(|notice| {
                notice.contains("rg_missing_path") || notice.contains("rg_literal_glob_path")
            })
        || !response
            .raw_output
            .windows(RG_ERROR.len())
            .any(|window| window == RG_ERROR)
    {
        return;
    }
    let output = String::from_utf8_lossy(&response.raw_output).into_owned();
    let cwd = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Ok(Some(advisory))) = tokio::time::timeout(
        Duration::from_millis(25),
        crate::tools::run_blocking_command_analysis(move || {
            missing_rg_path_advisory_with_cancellation(&output, &cwd, cancellation)
        }),
    )
    .await
    else {
        return;
    };
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(repair_notice) => format!("{repair_notice}\n\n{advisory}"),
        None => advisory,
    });
}

pub(super) async fn attach_hidden_rg_directory_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
    workspace: &crate::git_workspace::GitWorkspaceCache,
) {
    // Both exec_command and write_stdin use host-side directory/Git queries.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
        || !response.search_no_match_is_success()
    {
        return;
    }
    let Some(script) = response.hook_command.clone() else {
        return;
    };
    let directory = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Some(visible)) = tokio::time::timeout(Duration::from_millis(25), async {
        let candidates = crate::tools::run_blocking_command_analysis(move || {
            crate::tools::handlers::command_search::skipped_hidden_rg_directories_with_cancellation(
                &script, &directory, cancellation,
            )
        })
        .await
        .ok()?;
            if candidates.is_empty() {
                return None;
            }
            workspace.resolve_workspace_root(cwd).await.ok()??;
            Some(
                candidates
                    .into_iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>(),
            )
        })
        .await
    else {
        return;
    };
    if visible.is_empty() {
        return;
    }
    let advisory = format!(
        "rg_hidden_directories: no matches in the searched scope; without --hidden, rg skips hidden directories. Non-ignored candidates (bounded directory scan, not exhaustive):\n{}\nUse --hidden when these paths belong to the requested search scope.",
        visible.join("\n")
    );
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(previous) => format!("{previous}\n\n{advisory}"),
        None => advisory,
    });
}

pub(super) async fn finalize_sandbox_denial_artifact(
    pending_artifact: &crate::tools::command_output_artifact::RawOutputArtifact,
    preserved_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
    fallback_output: &[u8],
) -> crate::tools::command_output_artifact::RawOutputArtifact {
    match preserved_artifact {
        Some(artifact) => artifact,
        None => replace_raw_output_artifact(pending_artifact, fallback_output).await,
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
                exec_permission_approvals_enabled: self.options.exec_permission_approvals_enabled,
            },
            self.options.include_environment_id,
            self.options.include_shell_parameter,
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
        let environment_args: ExecCommandEnvironmentArgs = parse_arguments(&arguments)?;
        if !nested && environment_args.output_encoding.is_some() {
            return Err(command_argument_refusal(
                "output_encoding is supported only for exec_command inside Code Mode".to_string(),
            ));
        }
        let turn_environment = crate::tools::handlers::wait_for_observed_tool_environment(
            &step_context.environments,
            environment_args.environment_id.as_deref(),
            &cancellation_token,
        )
        .await
        .map_err(before_launch(command_not_started))?;
        let Some(turn_environment) = turn_environment.as_ref() else {
            return Err(command_not_started(
                "exec_command requires a selected execution environment".to_string(),
            ));
        };
        let native_environment_cwd = turn_environment.cwd().clone();
        let cwd = environment_args
            .workdir
            .as_deref()
            .filter(|workdir| !workdir.is_empty())
            .map_or_else(
                || Ok(native_environment_cwd.clone()),
                |workdir| native_environment_cwd.join(workdir),
            )
            .map_err(|err| command_argument_refusal(err.to_string()))?;
        let environment = Arc::clone(&turn_environment.environment);
        let fs = environment.get_filesystem();

        // A foreign cwd cannot seed the AbsolutePathBufGuard used to resolve relative paths in the
        // permissions config below. Consult the configured platform-sandbox requirement before
        // deciding whether parsing may continue without that base path.
        let command_permissions = crate::tools::sandboxing::command_permission_profile(&turn);
        let sandbox = select_initial(
            &command_permissions.file_system_sandbox_policy(),
            command_permissions.network_sandbox_policy(),
            SandboxablePreference::Auto,
            crate::tools::sandboxing::command_windows_sandbox_level(&turn),
            false,
        );
        // `to_abs_path()` alone cannot identify foreign drive paths: `file:///C:/repo` is
        // representable as `/C:/repo` on POSIX. Require the inferred convention to match too.
        let cwd_uses_native_convention =
            cwd.infer_path_convention() == Some(PathConvention::native());
        // TODO(anp): Remove this parsing split once sandboxing supports foreign paths.
        let native_cwd = match cwd.to_abs_path() {
            Ok(cwd) if cwd_uses_native_convention => Some(cwd),
            _ if sandbox == SandboxType::None => None,
            Err(err) => return Err(command_argument_refusal(err.to_string())),
            Ok(_) => {
                return Err(command_argument_refusal(format!(
                    "path URI `{cwd}` does not use the host's native {} path convention",
                    PathConvention::native()
                )));
            }
        };
        let mut args: ExecCommandArgs = match native_cwd.as_ref() {
            Some(native_cwd) => {
                // The base path only resolves paths nested in the permissions config types.
                parse_arguments_with_base_path(&arguments, native_cwd)?
            }
            None => {
                // Parsing without a base only skips relative-path resolution inside the
                // permissions config. That is safe only for a truly unsandboxed attempt;
                // sandboxed attempts fall through and return the conversion error below.
                parse_arguments(&arguments)?
            }
        };
        let environment_is_remote = environment.is_remote();
        // Only names that differ by case need a target-specific decision.
        let mut names = std::collections::BTreeSet::new();
        if args.env.keys().any(|name| !names.insert(name.to_ascii_uppercase())) {
            let target_windows = if environment_is_remote {
                environment.info().await
                    .map_err(|error| command_not_started(format!("could not determine target environment: {error}")))?
                    .operating_system
                    .map(|os| os.eq_ignore_ascii_case("windows"))
                    .or_else(|| native_environment_cwd.infer_path_convention()
                        .map(|convention| convention == PathConvention::Windows))
                    .ok_or_else(|| command_not_started("cannot resolve target case sensitivity for colliding command environment names".to_string()))?
            } else {
                cfg!(windows)
            };
            if target_windows {
                return Err(command_argument_refusal("Command environment contains case-insensitive duplicate names.".into()));
            }
        }
        context.env_overrides.clone_from(&args.env);
        // PostToolUse reports where a local command ran; remote paths keep the host cwd.
        let hook_tool_cwd = (!environment_is_remote).then(|| cwd.clone());
        let quiet_on_success = args.quiet_on_success;
        if environment_is_remote && !args.command_invocation().is_argv() {
            if turn_environment.shell.is_none() {
                return Err(command_argument_refusal(format!(
                    "environment `{}` does not report a shell",
                    turn_environment.environment_id
                )));
            }
            // TODO(anp): Resolve requested shells in remote environments instead of restricting
            // commands to the reported default shell.
            validate_and_consume_remote_shell(
                &mut args,
                turn_environment.shell.as_ref(),
                &turn_environment.environment_id,
            )
            .map_err(command_argument_refusal)?;
        }
        let allow_login_shell = turn.config.permissions.allow_login_shell;
        let (mut args, original_resolved_command) = get_command_async(
            args,
            session.as_ref(),
            turn_environment,
            allow_login_shell,
            environment_is_remote,
        )
        .await?;
        let original_invocation = args.command_invocation();
        if original_resolved_command.preflight_shell_type == Some(ShellType::PowerShell)
            && !environment_is_remote
        {
            codex_shell_command::PowershellAnalysisScope::select_executable(
                original_resolved_command.command[0].clone(),
            );
        }
        let policy_cwd = if !allow_native_analysis {
            None
        } else {
            native_cwd
                .as_ref()
                .map(codex_utils_absolute_path::AbsolutePathBuf::as_path)
        };
        let (mut policy_classification, mut policy_selection) =
            crate::validation::analyze_validation_policy_with_shell(
                original_invocation, original_resolved_command.preflight_shell_type, policy_cwd,
            )
            .await
            .map_err(|error| command_not_started(format!("command policy worker failed: {error}")))?;
        if let Some(reason) = policy_classification.full_dot_five_refusal() {
            return Ok(Box::new(crate::validation_task::policy_refusal(&turn, reason)));
        }
        let preflight = preflight_invocation_for_kd4_runtime(
            turn.config.features.enabled(Feature::Kd4Runtime),
            original_invocation,
            &original_resolved_command.safety_command,
            original_resolved_command.preflight_shell_type,
            policy_cwd,
        )
        .await
        // Returned before process reservation or spawn below.
        .map_err(|issue| {
            let message = format!("{issue}\nRegenerate the command and call `exec_command` again.");
            issue.into_pre_launch_error(message)
        })?;
        let repaired = preflight.repaired();
        let mut repair_notice = {
            let mut notices: Vec<_> = args.argument_notices(nested).collect();
            notices.extend(preflight.model_notice());
            (!notices.is_empty()).then(|| notices.join("\n"))
        };
        let validation_invocations = preflight.validation_invocations;
        let command_invocation = preflight.invocation;
        let invocation_changed = &command_invocation != original_invocation;
        if invocation_changed {
            (policy_classification, policy_selection) =
                crate::validation::analyze_validation_policy_with_shell(
                    &command_invocation, original_resolved_command.preflight_shell_type, policy_cwd,
                )
                .await
                .map_err(|error| command_not_started(format!("command policy worker failed: {error}")))?;
            args.replace_command_invocation(&command_invocation);
        }
        let resolved_command = if invocation_changed {
            let (updated_args, resolved) = get_command_async(
                args,
                session.as_ref(),
                turn_environment,
                allow_login_shell,
                environment_is_remote,
            )
            .await?;
            args = updated_args;
            resolved
        } else {
            original_resolved_command
        };
        let validation_analysis = crate::validation::resolve_command_launch_analysis_with_shell(
            &command_invocation,
            resolved_command.preflight_shell_type,
            policy_cwd,
            args.validation.clone(),
        );
        let search_analysis = async {
            if environment_is_remote || native_cwd.is_none() {
                return Ok(false);
            }
            let command = resolved_command.safety_command.clone();
            let shell_type = resolved_command.preflight_shell_type;
            crate::tools::run_blocking_command_analysis(move || {
                rg_search_no_match_eligible(&command, shell_type)
            })
            .await
            .map_err(|error| {
                command_not_started(format!("command search worker failed: {error}"))
            })
        };
        let managed_build_analysis = async {
            use crate::validation::ValidationPolicyClassification::{TargetedCompilation, Tooling};
            let Some(cwd) = policy_cwd.filter(|_| {
                nested && !args.tty && !args.pipe_stdin && !environment_is_remote
                    && matches!(policy_classification, TargetedCompilation | Tooling)
            }) else {
                return false;
            };
            let cwd = cwd.to_path_buf();
            let invocation = command_invocation.clone();
            let shell = resolved_command.preflight_shell_type;
            crate::tools::run_blocking_command_analysis(move || {
                is_managed_build(&invocation, shell, &cwd)
            })
            .await
            .unwrap_or(false)
        };
        // Pure launch analyses share inputs but not results. Join them before
        // applying observation/approval policy; no process starts in this phase.
        let (validation_result, search_no_match_eligible, managed_build) =
            tokio::join!(validation_analysis, search_analysis, managed_build_analysis);
        let (mut validation, long_running) = validation_result
            .map_err(|error| command_not_started(format!("command validation worker failed: {error}")))?;
        args.apply_validation_observation_policy(
            long_running || validation
                .as_ref()
                .is_some_and(crate::validation::CommandValidation::is_validation),
        );
        let validation_launch = validation.is_some()
                || matches!(
                    classify_validation_invocations(&validation_invocations),
                    ValidationClassification::Validation { .. }
                ) || policy_classification.is_validation();
        let search_no_match_eligible = if validation_launch {
            false
        } else {
            search_no_match_eligible?
        };
        let hook_command = command_invocation.display_command();
        // A representable remote cwd is not a host-local skill source.
        if !environment_is_remote && let Some(native_cwd) = native_cwd.as_ref() {
            maybe_emit_implicit_skill_invocation(
                session.as_ref(),
                context.turn.as_ref(),
                &hook_command,
                native_cwd,
            )
            .await;
        }
        let command = resolved_command.command;
        let safety_command = resolved_command.safety_command;
        let shell_type = resolved_command.shell_type;
        let use_login_shell = resolved_command.use_login_shell;
        let is_powershell_script = command_invocation.is_powershell_script();
        let shell_wrapper_is_owned = !command_invocation.is_argv();
        let command_for_display = hook_command.clone();

        let nested_search_window = args.uses_nested_search_window(nested, search_no_match_eligible);
        let yield_time_ms = args.observation_yield_time_ms(nested, search_no_match_eligible);
        let ExecCommandArgs {
            tty,
            pipe_stdin,
            stall_timeout_ms,
            max_output_tokens,
            sandbox_permissions,
            additional_permissions,
            justification,
            prefix_rule,
            force_fresh,
            ..
        } = args;

        // Preserve explicit caps for retention as well as display. Code mode
        // reapplies the original argument when projecting the result; inflating
        // it here could hide a reduction from prepare_recovery_artifact.
        let max_output_tokens = max_output_tokens.or_else(|| {
            crate::tools::shell_output_summary::source_read_output_budget(&hook_command)
        });

        let exec_permission_approvals_enabled =
            session.features().enabled(Feature::ExecPermissionApprovals);
        let requested_additional_permissions = additional_permissions.clone();
        let effective_additional_permissions = apply_granted_turn_permissions_uri(
            context.session.as_ref(),
            turn_environment.environment.approval_scope_id(),
            &cwd,
            sandbox_permissions,
            additional_permissions,
        )
        .await;
        let additional_permissions_allowed = exec_permission_approvals_enabled
            || (session.features().enabled(Feature::RequestPermissionsTool)
                && effective_additional_permissions.permissions_preapproved);

        // Sticky turn permissions have already been approved, so they should
        // continue through the normal exec approval flow for the command.
        if effective_additional_permissions
            .sandbox_permissions
            .requests_sandbox_override()
            && !effective_additional_permissions.permissions_preapproved
            && !allows_inline_sandbox_approval(context.turn.approval_policy.value())
        {
            let approval_policy = context.turn.approval_policy.value();
            return Err(FunctionCallError::permission_denied_before_execution(
                format!(
                    "approval policy is {approval_policy:?}; reject command — you cannot ask for escalated permissions if the approval policy is {approval_policy:?}"
                ),
                "approval_policy",
                "command_sandbox_override",
            ));
        }

        let implicit_grant = !sandbox_permissions.uses_additional_permissions()
            && !matches!(sandbox_permissions, SandboxPermissions::RequireEscalated)
            && requested_additional_permissions.is_none();
        let normalized_additional_permissions_uri = match if implicit_grant {
            Ok(effective_additional_permissions
                .additional_permissions_uri
                .clone())
        } else {
            normalize_and_validate_additional_permissions_uri(
                additional_permissions_allowed,
                context.turn.approval_policy.value(),
                effective_additional_permissions.sandbox_permissions,
                effective_additional_permissions
                    .additional_permissions_uri
                    .clone(),
                effective_additional_permissions.permissions_preapproved,
            )
        } {
            Ok(normalized) => normalized,
            Err(err) => {
                return Err(err);
            }
        };
        // A foreign grant cannot be represented by the host path type. Keep
        // its URI profile for the selected execution environment regardless.
        let normalized_additional_permissions = normalized_additional_permissions_uri
            .clone()
            .and_then(|permissions| {
                codex_protocol::models::AdditionalPermissionProfile::try_from(permissions).ok()
            });
        let sandbox_context = (
            sandbox_permissions,
            effective_additional_permissions.sandbox_permissions,
            &normalized_additional_permissions_uri,
            effective_additional_permissions.permissions_preapproved,
            context.turn.approval_policy.value(),
            crate::tools::sandboxing::command_windows_sandbox_level(&context.turn),
        );
        let runtime_context = format!(
            "shell={shell_type:?};login={use_login_shell};tty={tty};pipe_stdin={pipe_stdin};stall_timeout_ms={stall_timeout_ms:?};network={:?}",
            command_permissions.network_sandbox_policy(),
        );
        let input_context = format!("prefix={prefix_rule:?}");
        let effective_environment = manager.effective_environment(&context);
        let environment_hash = validation_environment_hash(&effective_environment);
        if let Some(validation) = validation.as_mut() {
            validation.execution_context = Some(crate::validation::ValidationExecutionContext {
                environment_id: turn_environment.environment_id.clone(),
                cwd: if !allow_native_analysis {
                    None
                } else {
                    native_cwd.as_ref().map(|cwd| cwd.as_path().to_path_buf())
                },
                command: command.clone(),
                environment_fingerprint: environment_hash.clone(),
            });
        }
        drop(preparation_phase);
        let baseline_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_workspace_baseline_wait");
        crate::tools::parallel::wait_for_workspace_baseline().await;
        drop(baseline_phase);
        let tracker_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_mutation_tracker_wait");
        let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
        drop(tracker_phase);
        let revision_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_repository_revision");
        let repository_epoch = session
            .services
            .command_execution
            .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
            .await;
        drop(revision_phase);
        let identity_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_workspace_identity");
        let workspace_identity = match cwd.to_abs_path() {
            Ok(cwd) if allow_native_analysis => {
                session
                    .services
                    .command_execution
                    .current_workspace_identity_hash(
                        &turn_environment.environment_id,
                        cwd.as_path(),
                    )
                    .await
            }
            _ => None,
        };
        drop(identity_phase);
        let key_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("exec_attempt_key");
        let validation_cwd = cwd.to_string();
        let attempt_key = CommandAttemptKey::new(
            self.tool_name().name.as_str(),
            &turn_environment.environment_id,
            validation_cwd.clone(),
            &command,
        )
        .with_environment_fingerprint(&environment_hash)
        .with_timeout_ms(None)
        .with_sandbox_context(&sandbox_context)
        .with_permission_context(&sandbox_context)
        .with_input_context(&input_context)
        .with_runtime_context(&runtime_context)
        .with_repository_epoch(repository_epoch)
        .with_workspace_identity(workspace_identity.as_deref());
        let attempt_key = attempt_key
            .with_search_no_match_eligibility(search_no_match_eligible)
            .with_search_environment(&effective_environment);
        drop(key_phase);
        let managed_build_wait_key = managed_build.then(|| ManagedBuildWaitKey {
            request_id: turn.sub_id.clone(),
            environment_owner: turn_environment.owner_id(),
            fingerprint: attempt_key.fingerprint(),
        });
        if let Some(key) = &managed_build_wait_key
            && let Some(refusal) = manager.managed_build_wait_refusal(key).await
        {
            return Err(FunctionCallError::structured(refusal));
        }
        let validation_attempt = validation_launch;
        let _suite_permit = match crate::validation_task::reserve_policy(
            &session, &turn, &call_id, policy_classification,
            validation_launch,
            policy_selection,
            &serde_json::json!([turn_environment.owner_id(), validation_cwd, environment_hash,
                sandbox_context, runtime_context, input_context]).to_string(),
            workspace_identity.as_deref(),
            &turn_environment.environment_id,
            &cwd,
            &command,
            !tty && !pipe_stdin && !environment_is_remote,
            &effective_environment,
            fs.as_ref(),
        ).await {
            Ok(permit) => permit,
            Err(refusal) => return Ok(refusal),
        };
        let attempt_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_attempt_freshness");
        if let Err(blocked) = session
            .services
            .command_execution
            .begin_attempt_with_freshness(&attempt_key, repaired, force_fresh)
            .await
        {
            return Err(command_not_started(
                blocked.render_for_model(),
            ));
        }
        drop(attempt_phase);

        let interception_phase =
            crate::tools::tool_dispatch_trace::begin_tool_phase("exec_patch_interception");
        let interception_started_at = std::time::Instant::now();
        let intercepted = intercept_apply_patch(
            validation_attempt,
            &command,
            &cwd,
            fs.as_ref(),
            turn_environment.clone(),
            context.session.clone(),
            context.turn.clone(),
            Some(&tracker),
            &context.call_id,
            "exec_command",
            cancellation_token.clone(),
        )
        .await;
        let interception_wall_time = interception_started_at.elapsed();
        drop(interception_phase);
        let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
        session
            .services
            .command_execution
            .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
            .await;
        match intercepted {
            Ok(Some(output)) => {
                let raw_output = output.into_text().into_bytes();
                let raw_output_artifact = if raw_output.len() > crate::tools::command_output_artifact::LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES { Some(create_raw_output_artifact(
                    turn.config.codex_home.as_path(),
                    &session.thread_id.to_string(),
                    &raw_output,
                )
                .await) } else { None };
                session
                    .services
                    .command_execution
                    .record_exit(&attempt_key, 0)
                    .await;
                let mut response = ExecCommandToolOutput {
                    stream_chunks: None,
                    stream_ranges: None,
                    output_ranges: Some(crate::unified_exec::head_tail_buffer::OutputChunkRanges {
                        range: 0..raw_output.len() as u64,
                        gap: None,
                    }),
                    process_output: None,
                    environment_receipt: None,
                    sandbox_denied: false,
                    error: None,
                    validation: validation.clone(),
                    event_call_id: String::new(),
                    chunk_id: String::new(),
                    wall_time: interception_wall_time,
                    raw_output,
                    truncation_policy: turn.model_info.truncation_policy.into(),
                    max_output_tokens,
                    process_id: None,
                    quiet_on_success: false,
                    session_capabilities: None,
                    exit_code: Some(0),
                    process_exited: true,
                    search_no_match: false,
                    original_token_count: None,
                    hook_command: Some(hook_command),
                    tool_cwd: hook_tool_cwd.clone(),
                    raw_output_artifact,
                    repair_notice,
                    validation_receipt_id: None,
                    criterion_evidence: None,
                    pending_deferred_completions: Vec::new(),
                };
                response
                    .prepare_recovery_artifact(
                        turn.config.codex_home.as_path(),
                        &session.thread_id.to_string(),
                    )
                    .await;
                return Ok(boxed_tool_output(response));
            }
            Ok(None) => {}
            Err(err) => {
                err.record_attempt_failure(&session.services.command_execution, &attempt_key)
                    .await;
                return Err(err.into_error());
            }
        }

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
            .duplicate_running_command_notice(&session.services.command_execution, &attempt_key)
            .await
        {
            repair_notice = Some(match repair_notice.take() {
                Some(existing) => format!("{existing}\n{notice}"),
                None => notice,
            });
        }
        let process_id_reservation = manager
            .reserve_process_id()
            .await
            .map_err(|error| command_not_started(error.to_string()))?;
        let process_id = process_id_reservation.process_id();
        let validation_targets = if !shell_wrapper_is_owned && !tty && !pipe_stdin && !environment_is_remote
            && turn.full_suite_budget.compilation_evidence_inputs(
                &crate::validation_task::reservation_owner(&session, &turn, &call_id),
            ).is_some()
        {
            Some(crate::validation_task::native_validation_targets(&session, &turn).await)
        } else { None };
        use crate::validation_task::NativeValidationProducer;
        let validation_producer = if let Some(targets) = validation_targets {
            Some(NativeValidationProducer::Compilation(targets))
        } else if allow_native_analysis && !shell_wrapper_is_owned && !tty && !pipe_stdin
            && !environment_is_remote && let Some(cwd) = native_cwd.as_ref()
        {
            crate::validation_task::kda_scan::begin(
                &turn, cwd.as_path(), &command, &effective_environment,
            ).await.map(NativeValidationProducer::KdaScan)
        } else {
            None
        };
        let mut validation_owner =
            crate::validation_task::ExecValidationOwner::Direct(validation_producer);
        let layout_probe = if !shell_wrapper_is_owned && !tty && !pipe_stdin
            && !environment_is_remote && let Some(cwd) = native_cwd.as_ref()
        {
            crate::tools::handlers::source_path_repair::completion::begin_probe(
                &turn, cwd.as_path(), &command,
            ).await
        } else {
            None
        };
        let exec_result = manager
            .exec_command(
                ExecCommandRequest {
                    validation: validation.clone(),
                    command,
                    command_for_safety: safety_command,
                    attempt_key: attempt_key.clone(),
                    managed_build_wait_key,
                    raw_output_artifact: raw_output_artifact.clone(),
                    shell_type,
                    shell_wrapper_is_owned,
                    hook_command: hook_command.clone(),
                    process_id,
                    yield_time_ms,
                    stall_timeout_ms,
                    max_output_tokens,
                    cwd: cwd.clone(),

                    normalization_cwd: if turn_environment.environment.is_remote() {
                        None
                    } else {
                        native_cwd.as_ref().map(|cwd| cwd.as_path().to_path_buf())
                    },
                    turn_environment: turn_environment.clone(),
                    tty,
                    pipe_stdin,
                    sandbox_permissions: effective_additional_permissions.sandbox_permissions,
                    additional_permissions: normalized_additional_permissions,
                    additional_permissions_uri: normalized_additional_permissions_uri,
                    additional_permissions_preapproved: effective_additional_permissions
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
        let exec_result = match (super::nested_failure_return_bound(context.source.nested_deadline()), exec_result) {
            (Some(bound), Err(UnifiedExecError::ProcessFailedWithOutput { mut output, .. })) => {
                // Finite nested launches always register a watcher. In the
                // failure path that watcher owns completion, the final process
                // artifact and repository observation. Re-entering those owners
                // here can strand bytes the manager has already acknowledged.
                output.max_output_tokens = max_output_tokens;
                output.truncation_policy = turn.model_info.truncation_policy.into();
                output.quiet_on_success = quiet_on_success;
                output.raw_output_artifact.get_or_insert(raw_output_artifact);
                if let Some(notice) = repair_notice {
                    output.repair_notice = Some(match output.repair_notice.take() {
                        Some(receipt) => format!("{notice}\n{receipt}"),
                        None => notice,
                    });
                }
                attach_powershell_failure_advisory(&mut output, shell_type, is_powershell_script);
                if !environment_is_remote && let Some(native_cwd) = native_cwd.as_ref() {
                    let _ = super::bounded_failure_read(
                        Some(bound),
                        attach_missing_rg_path_advisory(&mut output, native_cwd.as_path(), &turn),
                    )
                    .await;
                }
                super::retain_nested_failure_output(&mut output, &session, &turn, &call_id, false);
                record_nested_failure_cleanup_state(&session, process_id, output.process_id.is_some(), bound).await;
                return Ok(boxed_tool_output(*output));
            }
            (Some(bound), Err(UnifiedExecError::ToolHistoryPersistence { message, output, .. })) => {
                // The registered watcher already recorded the real exit. Do
                // not substitute an attempt-key update or treat failure to
                // publish it durably as an execution success.
                record_nested_failure_cleanup_state(&session, process_id, false, bound).await;
                return Err(FunctionCallError::Fatal(
                    super::preserve_durability_failure_output(message, output, &session, &turn, Some(&call_id))
                        .await,
                ));
            }
            (_, result) => result,
        };
        let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
        session
            .services
            .command_execution
            .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
            .await;
        let tracked_execution = session
            .services
            .command_execution
            .process_execution_identity(process_id)
            .await;
        let mut background_process_expected = false;
        let exec_result = match exec_result {
            Err(UnifiedExecError::ProcessFailedWithOutput { mut output, .. }) => {
                output.max_output_tokens = max_output_tokens;
                output.truncation_policy = turn.model_info.truncation_policy.into();
                Ok(*output)
            }
            other => other,
        };
        let result = match exec_result {
            Ok(mut response) => {
                response.quiet_on_success = quiet_on_success;
                background_process_expected = response.process_id.is_some();
                let finalized_artifact = response
                    .raw_output_artifact
                    .clone()
                    .unwrap_or_else(|| raw_output_artifact.clone());
                if let Some(notice) = repair_notice {
                    response.repair_notice = Some(match response.repair_notice.take() {
                        Some(receipt) => format!("{notice}\n{receipt}"),
                        None => notice,
                    });
                }
                // A script that prints only `output` must not mistake the
                // partial listing of a search that is still scanning for its
                // complete answer or for a no-match result.
                if nested_search_window && let Some(process_id) = response.process_id {
                    let notice = format!(
                        "Search still running after {} s: this output is partial and is not a no-match result. Poll with write_stdin using session_id {process_id} and incarnation from this result's session_capabilities. To stop the search and narrow the scope, use the same two fields with terminate: true.",
                        super::NESTED_SEARCH_EXEC_YIELD_TIME_MS / 1000,
                    );
                    response.repair_notice = Some(match response.repair_notice.take() {
                        Some(receipt) => format!("{receipt}\n{notice}"),
                        None => notice,
                    });
                }
                if let Some(process_id) = response.process_id {
                    if let Some(capabilities) = &response.session_capabilities {
                        session
                            .services
                            .command_execution
                            .update_running_artifact(process_id, capabilities.incarnation, finalized_artifact)
                            .await;
                    }
                } else if let Some(exit_code) = response.exit_code {
                    let tracked = if let Some((execution_id, parent_tool_execution_id)) =
                        tracked_execution.as_ref()
                    {
                        session
                            .services
                            .command_execution
                            .finish_running_process_with_execution_id(
                                process_id,
                                *execution_id,
                                parent_tool_execution_id,
                                Some(exit_code),
                            )
                            .await
                    } else {
                        CompletionApplyResult::Missing
                    };
                    if !matches!(
                        tracked,
                        CompletionApplyResult::Applied | CompletionApplyResult::AlreadyApplied
                    ) {
                        session
                            .services
                            .command_execution
                            .record_exit(&attempt_key, exit_code)
                            .await;
                    }
                }
                attach_powershell_failure_advisory(&mut response, shell_type, is_powershell_script);
                if !environment_is_remote && let Some(native_cwd) = native_cwd.as_ref() {
                    attach_missing_rg_path_advisory(&mut response, native_cwd.as_path(), &turn)
                        .await;
                    attach_hidden_rg_directory_advisory(
                        &mut response,
                        native_cwd.as_path(),
                        &turn,
                        &session.services.git_workspace,
                    )
                    .await;
                }
                response
                    .prepare_recovery_artifact(
                        turn.config.codex_home.as_path(),
                        &session.thread_id.to_string(),
                    )
                    .await;
                if !response.sandbox_denied
                    && let crate::validation_task::ExecValidationOwner::Direct(Some(producer)) = validation_owner
                {
                    match producer {
                        NativeValidationProducer::Compilation(targets) => {
                            crate::validation_task::retain_exec_compilation(
                                &session, &turn, &call_id, &mut response, &turn_environment, &cwd, Some(targets),
                            ).await;
                        }
                        NativeValidationProducer::KdaScan(admission) => {
                            if response.process_exited && response.process_id.is_none()
                                && response.error.is_none()
                                && let (Some(exit), Some(output)) = (response.exit_code, response.process_output.as_deref())
                                && let Some(proof) = crate::validation_task::kda_scan::retain(
                                    &session, &turn, &call_id, admission, output, exit, response.raw_output_artifact.clone(),
                                ).await
                            {
                                proof.attach(&mut response);
                            }
                        }
                    }
                }
                if let Some(probe) = layout_probe {
                    probe.settle(&turn, &response);
                }
                Ok(boxed_tool_output(response))
            }
            Err(UnifiedExecError::SandboxDenied {
                output,
                raw_output_artifact: preserved_artifact,
                ..
            }) => {
                let output_text = output.aggregated_output.text;
                let finalized_artifact = finalize_sandbox_denial_artifact(
                    &raw_output_artifact,
                    preserved_artifact,
                    output_text.as_bytes(),
                )
                .await;
                let tracked = if let Some((execution_id, parent_tool_execution_id)) =
                    tracked_execution.as_ref()
                {
                    session
                        .services
                        .command_execution
                        .finish_running_process_with_execution_id(
                            process_id,
                            *execution_id,
                            parent_tool_execution_id,
                            Some(output.exit_code),
                        )
                        .await
                } else {
                    CompletionApplyResult::Missing
                };
                if !matches!(
                    tracked,
                    CompletionApplyResult::Applied | CompletionApplyResult::AlreadyApplied
                ) {
                    session
                        .services
                        .command_execution
                        .record_exit(&attempt_key, output.exit_code)
                        .await;
                }
                let original_token_count = approx_token_count(&output_text);
                let mut response = ExecCommandToolOutput {
                    stream_chunks: None,
                    stream_ranges: None,
                    environment_receipt: codex_utils_pty::process_observation::ProcessObservationContext::current()
                        .map(|context| context.snapshot()),
                    output_ranges: Some(crate::unified_exec::head_tail_buffer::OutputChunkRanges {
                        range: 0..output_text.len() as u64,
                        gap: None,
                    }),
                    process_output: None,
                    sandbox_denied: true,
                    error: None,
                    validation: validation.clone(),
                    event_call_id: context.call_id.clone(),
                    chunk_id: generate_chunk_id(),
                    wall_time: output.duration,
                    raw_output: output_text.into_bytes(),
                    truncation_policy: turn.model_info.truncation_policy.into(),
                    max_output_tokens,
                    // Sandbox denial is terminal, so there is no live
                    quiet_on_success: false,
                    // process for write_stdin to resume.
                    process_id: None,
                    session_capabilities: None,
                    exit_code: Some(output.exit_code),
                    process_exited: true,
                    search_no_match: false,
                    original_token_count: Some(original_token_count),
                    hook_command: Some(hook_command),
                    tool_cwd: hook_tool_cwd.clone(),
                    raw_output_artifact: Some(finalized_artifact),
                    repair_notice,
                    validation_receipt_id: None,
                    criterion_evidence: None,
                    pending_deferred_completions: Vec::new(),
                };
                attach_powershell_failure_advisory(&mut response, shell_type, is_powershell_script);
                response
                    .prepare_recovery_artifact(
                        turn.config.codex_home.as_path(),
                        &session.thread_id.to_string(),
                    )
                    .await;
                Ok(boxed_tool_output(response))
            }
            Err(UnifiedExecError::ToolHistoryPersistence {
                message,
                exit_code,
                output,
                ..
            }) => {
                // The process completed; retain its actual outcome in command
                // accounting while ending this model turn on failed durability.
                let tracked = if let Some((execution_id, parent_tool_execution_id)) =
                    tracked_execution.as_ref()
                {
                    session
                        .services
                        .command_execution
                        .finish_running_process_with_execution_id(
                            process_id,
                            *execution_id,
                            parent_tool_execution_id,
                            Some(exit_code),
                        )
                        .await
                } else {
                    CompletionApplyResult::Missing
                };
                if !matches!(
                    tracked,
                    CompletionApplyResult::Applied | CompletionApplyResult::AlreadyApplied
                ) {
                    session
                        .services
                        .command_execution
                        .record_exit(&attempt_key, exit_code)
                        .await;
                }
                Err(FunctionCallError::Fatal(
                    super::preserve_durability_failure_output(
                        message,
                        output,
                        &session,
                        &turn,
                        None,
                    )
                    .await,
                ))
            }
            Err(err) => {
                let proven_launch_refusal = matches!(
                    &err,
                    UnifiedExecError::CreateProcess { refusal: Some(_), .. }
                );
                // A generic error is not native exit evidence. Once registered,
                // only the owner/watcher's authoritative outcome may finish it.
                // A watcher may already have retired a registered identity, so
                // absence from the live ledger is not proof of a pre-spawn failure.
                if proven_launch_refusal && tracked_execution.is_none() {
                    session
                        .services
                        .command_execution
                        .record_exit(&attempt_key, -1)
                        .await;
                }
                let repair = repair_notice
                    .as_deref()
                    .map_or(String::new(), |notice| format!("\n{notice}"));
                exec_command_error_output(
                    &command_for_display,
                    &err,
                    &repair,
                    tracked_execution.is_none(),
                )
            }
        };
        let running_process_after_cleanup = session
            .services
            .command_execution
            .running_process(process_id)
            .await
            .is_some();
        crate::tools::tool_dispatch_trace::record_exec_cleanup_state(
            background_process_expected,
            running_process_after_cleanup,
        );
        result
    }
}

impl CoreToolRuntime for ExecCommandHandler {
    fn prepares_during_workspace_baseline(&self) -> bool {
        true
    }

    fn command_argument_format(&self) -> Option<crate::tools::registry::CommandArgumentFormat> {
        Some(crate::tools::registry::CommandArgumentFormat::Exec)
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
        matches!(payload, ToolPayload::Function { .. }).then(HookToolName::exec_command)
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let tool_name = self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?;

        exec_command_hook_input(arguments).map(|tool_input| PreToolUsePayload {
            tool_name,
            tool_input,
        })
    }

    /// Resolves `workdir` against the selected environment exactly as
    /// `handle_call` does. Remote commands and unresolvable selections keep the
    /// host cwd; the handler still rejects invalid selections before launch.
    fn pre_tool_use_cwd(&self, invocation: &ToolInvocation) -> Option<codex_utils_path_uri::PathUri> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let args: ExecCommandEnvironmentArgs = parse_arguments(arguments).ok()?;
        let environment = crate::tools::handlers::resolve_tool_environment(
            &invocation.step_context.environments,
            args.environment_id.as_deref(),
        )
        .ok()??;
        if environment.environment.is_remote() {
            return None;
        }
        let environment_cwd = environment.cwd();
        args.workdir
            .as_deref()
            .filter(|workdir| !workdir.is_empty())
            .map_or_else(
                || Ok(environment_cwd.clone()),
                |workdir| environment_cwd.join(workdir),
            )
            .ok()
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Function { .. }).then(HookToolName::exec_command)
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
        post_unified_exec_tool_use_payload(invocation, result)
    }
}

async fn record_nested_failure_cleanup_state(
    session: &crate::session::Session,
    process_id: u32,
    background_process_expected: bool,
    bound: tokio::time::Instant,
) {
    if let Ok(running) = super::bounded_failure_read(
        Some(bound),
        session.services.command_execution.running_process(process_id),
    )
    .await
    {
        crate::tools::tool_dispatch_trace::record_exec_cleanup_state(
            background_process_expected,
            running.is_some(),
        );
    }
}

fn emit_unified_exec_tty_metric(session_telemetry: &SessionTelemetry, tty: bool) {
    session_telemetry.counter(
        TOOL_CALL_UNIFIED_EXEC_METRIC,
        /*inc*/ 1,
        &[("tty", if tty { "true" } else { "false" })],
    );
}

fn exec_command_error_output(
    command_for_display: &str,
    error: &UnifiedExecError,
    repair: &str,
    no_process_registered: bool,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    // Lead with the reason and bound the echoed command: a long script echoed
    // first pushed the reason past the nested-result bound, so the model saw
    // only the command it had just written.
    const COMMAND_PREVIEW_CHARS: usize = 200;
    let command = if command_for_display.chars().count() > COMMAND_PREVIEW_CHARS {
        let preview = command_for_display
            .chars()
            .take(COMMAND_PREVIEW_CHARS)
            .collect::<String>();
        format!("`{preview}...` ({} bytes)", command_for_display.len())
    } else {
        format!("`{command_for_display}`")
    };
    let message = format!("exec_command failed: {error}{repair}\ncommand: {command}");
    use codex_protocol::tool_failure::ToolFailure;
    use codex_protocol::tool_failure::ToolFailureCode;
    let failure = match error {
        UnifiedExecError::ApprovalRefused(failure) => failure.as_ref().clone(),
        UnifiedExecError::RemoteStart { error } => {
            if let Some(scope) = error.process_start_permission_scope() {
                return Err(FunctionCallError::permission_denied_before_execution(
                    message,
                    "operating_system",
                    scope,
                ));
            }
            if error.process_start_was_cancelled_before_launch() {
                ToolFailure::no_effects(ToolFailureCode::Cancelled, message)
            } else {
                ToolFailure::new(ToolFailureCode::UncertainEffects, message)
            }
        }
        UnifiedExecError::LaunchInputRefused { kind, .. } if no_process_registered => {
            ToolFailure::handler_refusal(ToolFailureCode::InvalidInput, message, kind)
        }
        UnifiedExecError::CreateProcess {
            refusal: Some(std::io::ErrorKind::PermissionDenied),
            ..
        } if no_process_registered => {
            return Err(FunctionCallError::permission_denied_before_execution(
                message, "operating_system", "local_process_launch",
            ));
        }
        UnifiedExecError::CreateProcess {
            refusal: Some(std::io::ErrorKind::NotFound),
            ..
        } if no_process_registered => {
            ToolFailure::handler_refusal(ToolFailureCode::InvalidInput, message, "launch_not_found")
        }
        UnifiedExecError::CreateProcess { refusal: Some(_), .. } if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message)
        }
        // PTY setup, OS creation, and post-spawn handoff share the untyped
        // error path. No registered handle does not prove that nothing ran.
        UnifiedExecError::CreateProcess { .. } => {
            ToolFailure::new(ToolFailureCode::UncertainEffects, message)
        }
        UnifiedExecError::MissingCommandLine | UnifiedExecError::ForeignPath { .. } => {
            ToolFailure::no_effects(ToolFailureCode::InvalidInput, message)
        }
        // The process owner cancelled before its launch boundary; nothing ran.
        UnifiedExecError::CancelledBeforeLaunch if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::Cancelled, message)
        }
        // Only the orchestrator's approval stage denies, before the launch attempt.
        UnifiedExecError::PermissionDenied { .. } if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::PermissionDenied, message)
        }
        UnifiedExecError::SandboxDenied { .. } | UnifiedExecError::PermissionDenied { .. } => {
            ToolFailure::new(ToolFailureCode::PermissionDenied, message)
        }
        _ => ToolFailure::new(ToolFailureCode::UncertainEffects, message),
    };
    Err(FunctionCallError::structured(failure))
}
