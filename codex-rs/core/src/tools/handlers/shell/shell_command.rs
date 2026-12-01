use std::sync::Arc;

use codex_features::Feature;
use codex_protocol::models::ShellCommandToolCallParams;
use codex_tools::ToolName;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::looks_like_validation_command;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;

use crate::FunctionCallError;
use crate::exec::DEFAULT_EXEC_COMMAND_TIMEOUT_MS;
use crate::exec::ExecCapturePolicy;
use crate::exec::ExecParams;
use crate::exec_env::create_env;
use crate::exec_env::inject_permission_profile_env;
use crate::maybe_emit_implicit_skill_invocation;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::Shell;
use crate::shell::ShellType;
use crate::shell::get_shell;
use crate::shell::resolve_use_login_shell;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::before_launch;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::command_not_started;
use crate::tools::handlers::command_preflight::preflight_invocation_for_kd4_runtime;
use crate::tools::handlers::command_search::rg_search_no_match_eligible;
use crate::tools::handlers::command_shape::CommandInvocation;
use crate::tools::handlers::parse_arguments_with_base_path;
use crate::tools::handlers::resolve_workdir_base_path;
use crate::tools::handlers::rewrite_function_command_invocation;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::validation::ValidationClassification;
use crate::validation::classify_validation_invocations;
use codex_tools::ToolSpec;

use super::super::shell_spec::CommandToolOptions;
use super::super::shell_spec::create_foreign_shell_command_tool;
use super::super::shell_spec::create_shell_command_tool_for_policy;
use super::super::unified_exec::ExecCommandHandler;
use super::super::unified_exec::ExecCommandHandlerOptions;
use super::RunExecLikeArgs;
use super::parse_shell_command_hook_invocation;
use super::run_exec_like;
use super::validation_environment_hash;

pub(super) fn effective_stall_timeout_ms(
    timeout_ms: Option<u64>,
    requested_stall_timeout_ms: Option<u64>,
) -> Option<u64> {
    let hard_timeout_ms = timeout_ms.unwrap_or(DEFAULT_EXEC_COMMAND_TIMEOUT_MS);
    let stall_timeout_ms = match requested_stall_timeout_ms {
        Some(0) => return None,
        Some(stall_timeout_ms) => stall_timeout_ms,
        None => crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS,
    };

    (stall_timeout_ms < hard_timeout_ms).then_some(stall_timeout_ms)
}

pub struct ShellCommandHandler {
    options: ShellCommandHandlerOptions,
}

#[derive(Clone, Copy)]
pub(crate) struct ShellCommandHandlerOptions {
    pub(crate) forward_to_unified_exec: bool,
    pub(crate) allow_login_shell: bool,
    pub(crate) allow_escalated_sandbox_permissions: bool,
    pub(crate) exec_permission_approvals_enabled: bool,
}

impl ShellCommandHandler {
    fn forward_arguments_to_unified_exec(
        arguments: &str,
        environment_id: &str,
        allow_login_shell: bool,
    ) -> Result<String, FunctionCallError> {
        let mut value: serde_json::Value = serde_json::from_str(arguments).map_err(|err| {
            FunctionCallError::RespondToModel(format!("invalid shell_command arguments: {err}"))
        })?;
        let object = value.as_object_mut().ok_or_else(|| {
            FunctionCallError::RespondToModel(
                "shell_command arguments must be a JSON object".to_string(),
            )
        })?;
        if let Some(command) = object.remove("command") {
            object.insert("cmd".to_string(), command);
        }
        object.insert(
            "environment_id".to_string(),
            serde_json::Value::String(environment_id.to_string()),
        );
        if !allow_login_shell && !object.contains_key("login") && !object.contains_key("program") {
            object.insert("login".to_string(), serde_json::Value::Bool(false));
        }
        serde_json::to_string(&value).map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "failed to forward shell_command arguments: {err}"
            ))
        })
    }

    pub(crate) fn new(options: ShellCommandHandlerOptions) -> Self {
        Self { options }
    }

    pub(super) fn to_exec_params_with_shell(
        params: &ShellCommandToolCallParams,
        invocation: &CommandInvocation,
        session: &crate::session::session::Session,
        turn_context: &TurnContext,
        cwd: AbsolutePathBuf,
        allow_login_shell: bool,
        shell: Option<&Shell>,
    ) -> Result<ExecParams, FunctionCallError> {
        let use_login_shell = resolve_use_login_shell(params.login, allow_login_shell)
            .map_err(FunctionCallError::RespondToModel)?;
        let command = match invocation.direct_argv() {
            Some(argv) => argv,
            None => invocation.to_exec_args(require_invocation_shell(shell)?, use_login_shell)?,
        };

        let mut env = create_env(
            &turn_context.config.permissions.shell_environment_policy,
            Some(session.thread_id),
        );
        let active_permission_profile = turn_context.config.permissions.active_permission_profile();
        inject_permission_profile_env(&mut env, active_permission_profile.as_ref());

        Ok(ExecParams {
            command,
            codex_home: turn_context.config.codex_home.clone(),
            cwd,
            expiration: params
                .timeout_ms
                .or_else(|| {
                    looks_like_validation_command(&invocation.display_command())
                        .then_some(super::VALIDATION_COMMAND_TIMEOUT_MS)
                })
                .into(),
            capture_policy: ExecCapturePolicy::ShellTool,
            env,
            sandbox_permissions: params.sandbox_permissions.unwrap_or_default(),
            windows_sandbox_level: turn_context.windows_sandbox_level,
            windows_sandbox_private_desktop: turn_context
                .config
                .permissions
                .windows_sandbox_private_desktop,
            justification: params.justification.clone(),
            arg0: None,
        })
    }
}

impl Default for ShellCommandHandler {
    fn default() -> Self {
        Self::new(ShellCommandHandlerOptions {
            forward_to_unified_exec: false,
            allow_login_shell: false,
            allow_escalated_sandbox_permissions: false,
            exec_permission_approvals_enabled: false,
        })
    }
}

impl ToolExecutor<ToolInvocation> for ShellCommandHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(crate::tools::SHELL_COMMAND_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        if self.options.forward_to_unified_exec {
            return create_foreign_shell_command_tool(
                CommandToolOptions {
                    allow_login_shell: self.options.allow_login_shell,
                    exec_permission_approvals_enabled: self
                        .options
                        .exec_permission_approvals_enabled,
                },
                self.options.allow_escalated_sandbox_permissions,
            );
        }
        create_shell_command_tool_for_policy(
            CommandToolOptions {
                allow_login_shell: self.options.allow_login_shell,
                exec_permission_approvals_enabled: self.options.exec_permission_approvals_enabled,
            },
            self.options.allow_escalated_sandbox_permissions,
        )
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(
            codex_shell_command::PowershellAnalysisScope::default()
                .scope(self.handle_call(invocation)),
        )
    }
}

impl ShellCommandHandler {
    pub(crate) async fn handle_call(
        &self,
        mut invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let Some(turn_environment) = crate::tools::handlers::wait_for_observed_tool_environment(
            &invocation.step_context.environments,
            None,
            &invocation.cancellation_token,
        )
        .await
        .map_err(before_launch(command_not_started))?
        else {
            return Err(command_not_started(
                "shell is unavailable in this session".to_string(),
            ));
        };
        let cwd_uses_native_convention =
            turn_environment.cwd().infer_path_convention() == Some(PathConvention::native());
        if turn_environment.environment.is_remote() || !cwd_uses_native_convention {
            let turn = &invocation.step_context.turn;
            let allow_login_shell = turn.config.permissions.allow_login_shell;
            let ToolPayload::Function { arguments } = &mut invocation.payload else {
                return Err(command_argument_refusal(
                    "unsupported payload for shell_command handler".to_string(),
                ));
            };
            *arguments = Self::forward_arguments_to_unified_exec(
                arguments,
                &turn_environment.environment_id,
                allow_login_shell,
            )
            .map_err(before_launch(command_argument_refusal))?;
            return ExecCommandHandler::new(ExecCommandHandlerOptions {
                allow_login_shell: self.options.allow_login_shell,
                allow_escalated_sandbox_permissions: self
                    .options
                    .allow_escalated_sandbox_permissions,
                exec_permission_approvals_enabled: self.options.exec_permission_approvals_enabled,
                include_environment_id: true,
                include_shell_parameter: true,
            })
            .handle_call(invocation)
            .await;
        }

        let allow_native_analysis = crate::tools::parallel::native_workspace_analysis_cwd(
            &invocation.step_context, &invocation.payload,
        ).is_some();
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            source: tool_call_source,
            payload,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let tool_name = self.tool_name();
        let ToolPayload::Function { arguments } = payload else {
            return Err(command_argument_refusal(format!(
                "unsupported payload for shell_command handler: {tool_name}"
            )));
        };

        let environment_cwd = turn_environment.cwd().to_abs_path().map_err(|err| {
            command_not_started(format!(
                "shell_command cwd `{}` is not native to the Codex host: {err}",
                turn_environment.cwd()
            ))
        })?;
        let cwd = resolve_workdir_base_path(&arguments, &environment_cwd)?;
        let mut params: ShellCommandToolCallParams =
            parse_arguments_with_base_path(&arguments, &cwd)?;
        // KD4 has no sandbox: legacy per-command overrides and additional
        // permission requests are accepted but never refused or prompted,
        // because every command already runs with full access.
        params.sandbox_permissions = None;
        params.additional_permissions = None;
        let original_invocation = CommandInvocation::from_parts(
            "shell_command",
            "command",
            params.command.as_deref(),
            params.kind.as_deref(),
            params.program.as_deref(),
            params.args.as_deref(),
            params.script_body.as_deref(),
        )
        .map_err(before_launch(command_argument_refusal))?;
        let prefix_rule = params.prefix_rule.clone();
        let allow_login_shell = turn.config.permissions.allow_login_shell;
        let use_login_shell = resolve_use_login_shell(params.login, allow_login_shell)
            .map_err(command_argument_refusal)?;
        let original_safety_shell = resolve_invocation_shell(
            session.as_ref(),
            &original_invocation,
            &turn_environment,
            params.shell.as_deref(),
            params.login,
        )
        .await?;
        if let Some(shell) = &original_safety_shell
            && shell.shell_type == ShellType::PowerShell
        {
            codex_shell_command::PowershellAnalysisScope::select_executable(
                shell.shell_path.to_string_lossy().into_owned(),
            );
        }
        let original_safety_command =
            invocation_safety_args(&original_invocation, original_safety_shell.as_ref(), use_login_shell)
                .map_err(before_launch(command_argument_refusal))?;
        let original_shell_type = original_safety_shell.as_ref().map(|shell| shell.shell_type);
        let (mut policy_classification, mut policy_selection) =
            crate::validation::analyze_validation_policy_with_shell(
                &original_invocation, original_shell_type,
                allow_native_analysis.then_some(cwd.as_path()),
            )
            .await
            .map_err(|error| command_not_started(format!("command policy worker failed: {error}")))?;
        if let Some(refusal) = crate::validation_task::mode_refusal(
            &turn, policy_classification,
        ) {
            return Ok(boxed_tool_output(refusal));
        }
        let preflight = preflight_invocation_for_kd4_runtime(
            turn.config.features.enabled(Feature::Kd4Runtime),
            &original_invocation,
            &original_safety_command,
            original_shell_type,
            allow_native_analysis.then_some(cwd.as_path()),
        )
        .await
        // Returned before the runtime launches anything below.
        .map_err(|issue| {
            let message =
                format!("{issue}\nRegenerate the command and call `shell_command` again.");
            issue.into_pre_launch_error(message)
        })?;
        let command_repaired = preflight.repaired();
        let repair_notice = preflight.model_notice();
        let validation_invocations = preflight.validation_invocations;
        let command_invocation = preflight.invocation;
        let invocation_changed = command_invocation != original_invocation;
        if invocation_changed {
            (policy_classification, policy_selection) =
                crate::validation::analyze_validation_policy_with_shell(
                    &command_invocation, original_shell_type,
                    allow_native_analysis.then_some(cwd.as_path()),
                )
                .await
                .map_err(|error| command_not_started(format!("command policy worker failed: {error}")))?;
            if let Some(refusal) = crate::validation_task::mode_refusal(
                &turn, policy_classification,
            ) {
                return Ok(boxed_tool_output(refusal));
            }
        }
        let validation = crate::validation::resolve_command_validation_with_shell(
            &command_invocation,
            original_shell_type,
            allow_native_analysis.then_some(cwd.as_path()),
            params.validation.clone(),
        )
        .await
        .map_err(|error| command_not_started(format!("command validation worker failed: {error}")))?;
        let validation_launch = validation.is_some()
            || matches!(
                classify_validation_invocations(&validation_invocations),
                ValidationClassification::Validation { .. }
            ) || policy_classification.is_validation();
        let hook_command = command_invocation.display_command();
        maybe_emit_implicit_skill_invocation(session.as_ref(), turn.as_ref(), &hook_command, &cwd)
            .await;
        let safety_shell = if invocation_changed {
            resolve_invocation_shell(
                session.as_ref(),
                &command_invocation,
                &turn_environment,
                params.shell.as_deref(),
                params.login,
            )
            .await?
        } else {
            original_safety_shell
        };
        let safety_command = if invocation_changed {
            invocation_safety_args(&command_invocation, safety_shell.as_ref(), use_login_shell)
                .map_err(before_launch(command_argument_refusal))?
        } else {
            original_safety_command.clone()
        };
        let shell_wrapper_is_owned = !command_invocation.is_argv();
        let shell_type = safety_shell.as_ref().map(|shell| shell.shell_type);
        let is_powershell_script = command_invocation.is_powershell_script();
        let exec_params = Self::to_exec_params_with_shell(
            &params,
            &command_invocation,
            session.as_ref(),
            turn.as_ref(),
            cwd,
            allow_login_shell,
            safety_shell.as_ref(),
        )
        .map_err(before_launch(command_argument_refusal))?;
        let sandbox_context = (
            params.sandbox_permissions.unwrap_or_default(),
            &params.additional_permissions,
            turn.approval_policy.value(),
            turn.permission_profile(),
            turn.windows_sandbox_level,
            exec_params.windows_sandbox_private_desktop,
        );
        let timeout_ms = exec_params.expiration.timeout_ms();
        let stall_timeout_ms = if validation_launch && params.stall_timeout_ms.is_none() {
            None
        } else {
            effective_stall_timeout_ms(timeout_ms, params.stall_timeout_ms)
        };
        let runtime_context = format!(
            "shell={shell_type:?};login={use_login_shell};capture={:?};stall_timeout_ms={:?}",
            exec_params.capture_policy,
            stall_timeout_ms,
        );
        let environment_hash = validation_environment_hash(&exec_params.env);
        let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
        let repository_epoch = session
            .services
            .command_execution
            .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
            .await;
        let workspace_identity = if allow_native_analysis {
            session.services.command_execution.current_workspace_identity_hash(
                &turn_environment.environment_id, exec_params.cwd.as_path(),
            ).await
        } else {
            None
        };
        let validation_cwd = PathUri::from_abs_path(&exec_params.cwd).to_string();
        let attempt_key = if !validation_launch {
            let attempt_key = CommandAttemptKey::new(
                tool_name.name.as_str(),
                &turn_environment.environment_id,
                validation_cwd.clone(),
                &exec_params.command,
            )
            .with_environment_fingerprint(&environment_hash)
            .with_timeout_ms(timeout_ms)
            .with_sandbox_context(&sandbox_context)
            .with_input_context(&prefix_rule)
            .with_runtime_context(&runtime_context)
            .with_repository_epoch(repository_epoch)
            .with_workspace_identity(workspace_identity.as_deref());
            let search_command = safety_command.clone();
            let eligible = crate::tools::run_blocking_command_analysis(move || {
                rg_search_no_match_eligible(&search_command, shell_type)
            }).await.map_err(|error| {
                command_not_started(format!("command search worker failed: {error}"))
            })?;
            let attempt_key = attempt_key
                .with_search_no_match_eligibility(eligible)
                .with_search_environment(&exec_params.env);
            Some(attempt_key)
        } else {
            None
        };
        let _suite_permit = match crate::validation_task::reserve_policy(
            &session, &turn, &call_id, policy_classification,
            validation_launch,
            policy_selection,
            &serde_json::json!([turn_environment.owner_id(), validation_cwd, environment_hash,
                sandbox_context, runtime_context, prefix_rule]).to_string(),
            workspace_identity.as_deref(),
            &turn_environment.environment_id,
            &PathUri::from_abs_path(&exec_params.cwd),
            &exec_params.command,
            false,
            &exec_params.env,
            turn_environment.environment.get_filesystem().as_ref(),
        ).await {
            Ok(permit) => permit,
            Err(refusal) => return Ok(refusal),
        };
        let run_args = RunExecLikeArgs {
            max_output_tokens: params.max_output_tokens,
            quiet_on_success: params.quiet_on_success.unwrap_or(false),
            validation,
            tool_name,
            exec_params,
            stall_timeout_ms,
            cancellation_token,
            hook_command,
            safety_command,
            shell_type,
            shell_wrapper_is_owned,
            is_powershell_script,
            additional_permissions: params.additional_permissions,
            prefix_rule,
            session,
            turn,
            turn_environment,
            tracker,
            call_id,
            tool_call_source,
            attempt_key,
            repair_notice,
            command_repaired,
            force_fresh: params.force_fresh.unwrap_or(false),
            validation_launch,
        };
        run_exec_like(run_args).await.map(boxed_tool_output)
    }
}

fn require_invocation_shell(shell: Option<&Shell>) -> Result<&Shell, FunctionCallError> {
    shell.ok_or_else(|| command_not_started("script command requires an environment shell".into()))
}

fn invocation_safety_args(
    invocation: &CommandInvocation,
    shell: Option<&Shell>,
    use_login_shell: bool,
) -> Result<Vec<String>, FunctionCallError> {
    match invocation.direct_argv() {
        Some(argv) => Ok(argv),
        None => invocation.to_safety_args(require_invocation_shell(shell)?, use_login_shell),
    }
}

async fn resolve_invocation_shell(
    session: &crate::session::Session,
    invocation: &CommandInvocation,
    environment: &TurnEnvironment,
    requested_shell: Option<&str>,
    login: Option<bool>,
) -> Result<Option<Shell>, FunctionCallError> {
    if invocation.is_argv() {
        if requested_shell.is_some() {
            return Err(command_argument_refusal(
                "`shell` is only valid for shell scripts, not program/args.".into(),
            ));
        }
        if login.is_some() {
            return Err(command_argument_refusal(
                "`login` is only valid for shell scripts, not program/args.".into(),
            ));
        }
        return Ok(None);
    }
    let session_shell = session
        .shell_for_environment(environment)
        .await
        .map_err(|error| command_not_started(error.to_string()))?;
    let shell = resolve_command_shell_async(
        invocation, environment, session_shell.as_ref(), requested_shell,
    ).await?;
    if shell.shell_type == ShellType::Cmd && login == Some(true) {
        return Err(command_argument_refusal(
            "cmd.exe does not support login/profile loading; omit `login` or set it to false.".into(),
        ));
    }
    Ok(Some(shell))
}

async fn resolve_command_shell_async(
    invocation: &CommandInvocation,
    turn_environment: &TurnEnvironment,
    session_shell: &Shell,
    requested_shell: Option<&str>,
) -> Result<Shell, FunctionCallError> {
    let environment_shell = turn_environment.shell.as_ref().unwrap_or(session_shell);
    if requested_shell.is_none() && (!invocation.is_powershell_script()
        || environment_shell.shell_type == ShellType::PowerShell
        || turn_environment.environment.is_remote())
    {
        return resolve_command_shell(invocation, turn_environment, session_shell, requested_shell);
    }
    let invocation = invocation.clone();
    let turn_environment = turn_environment.clone();
    let session_shell = session_shell.clone();
    let requested_shell = requested_shell.map(str::to_owned);
    crate::tools::run_blocking_command_analysis(move || {
        resolve_command_shell(
            &invocation,
            &turn_environment,
            &session_shell,
            requested_shell.as_deref(),
        )
    })
    .await
    .map_err(|error| {
        command_not_started(format!("shell discovery worker failed: {error}"))
    })?
}

pub(super) fn resolve_command_shell(
    invocation: &CommandInvocation,
    turn_environment: &TurnEnvironment,
    session_shell: &Shell,
    requested_shell: Option<&str>,
) -> Result<Shell, FunctionCallError> {
    let environment_shell = turn_environment.shell.as_ref().unwrap_or(session_shell);
    if let Some(requested) = requested_shell {
        if invocation.is_argv() {
            return Err(command_argument_refusal(
                "`shell` is only valid for shell scripts, not program/args.".into(),
            ));
        }
        let selected = if turn_environment.environment.is_remote() {
            if requested != environment_shell.shell_path.to_string_lossy() {
                return Err(command_argument_refusal("Remote shell overrides must exactly match the reported executable; alternate executables are not supported.".into()));
            }
            environment_shell.clone()
        } else {
            crate::shell::get_shell_by_model_provided_path(&std::path::PathBuf::from(requested))
                .map_err(|error| command_argument_refusal(error.to_string()))?
        };
        if invocation.is_powershell_script() && selected.shell_type != ShellType::PowerShell {
            return Err(command_argument_refusal(
                "`script_body` requires a PowerShell executable.".into(),
            ));
        }
        return Ok(selected);
    }
    if !invocation.is_powershell_script() {
        return Ok(environment_shell.clone());
    }
    if environment_shell.shell_type == ShellType::PowerShell {
        return Ok(environment_shell.clone());
    }
    if turn_environment.environment.is_remote() {
        return Err(command_argument_refusal(
            "`kind: \"powershell_script\"` requires the selected remote environment to report PowerShell."
                .to_string(),
        ));
    }

    get_shell(ShellType::PowerShell, /*path*/ None).ok_or_else(|| {
        command_argument_refusal(
            "`kind: \"powershell_script\"` requires PowerShell in this environment; use `kind: \"script\"` with an available shell instead."
                .to_string(),
        )
    })
}

impl CoreToolRuntime for ShellCommandHandler {
    fn command_argument_format(&self) -> Option<crate::tools::registry::CommandArgumentFormat> {
        Some(crate::tools::registry::CommandArgumentFormat::Shell)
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
        self.options.forward_to_unified_exec
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
    ) -> Option<HookToolName> {
        matches!(payload, ToolPayload::Function { .. }).then(HookToolName::shell_command)
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let tool_name = self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?;
        parse_shell_command_hook_invocation(arguments)
            .ok()
            .map(|command| PreToolUsePayload {
                tool_name,
                tool_input: command.hook_input(),
            })
    }

    /// Mirrors `handle_call`'s local cwd resolution. Remote or non-native
    /// environments are forwarded to `exec_command` and keep the host cwd.
    fn pre_tool_use_cwd(&self, invocation: &ToolInvocation) -> Option<PathUri> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let environment = crate::tools::handlers::resolve_tool_environment(
            &invocation.step_context.environments,
            None,
        )
        .ok()??;
        if environment.environment.is_remote()
            || environment.cwd().infer_path_convention() != Some(PathConvention::native())
        {
            return None;
        }
        let environment_cwd = environment.cwd().to_abs_path().ok()?;
        resolve_workdir_base_path(arguments, &environment_cwd)
            .ok()
            .map(|cwd| PathUri::from_abs_path(&cwd))
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Function { .. })
            .then(HookToolName::shell_command)
    }

    fn with_updated_hook_input(
        &self,
        mut invocation: ToolInvocation,
        updated_input: serde_json::Value,
    ) -> Result<ToolInvocation, FunctionCallError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(FunctionCallError::RespondToModel(
                "hook input rewrite received unsupported shell_command payload".to_string(),
            ));
        };
        let command_invocation = parse_shell_command_hook_invocation(&arguments)?;
        invocation.payload = ToolPayload::Function {
            arguments: rewrite_function_command_invocation(
                &arguments,
                "shell_command",
                "command",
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
        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let command = parse_shell_command_hook_invocation(arguments).ok()?;
        Some(PostToolUsePayload {
            tool_name: HookToolName::shell_command(),
            tool_use_id: invocation.call_id.clone(),
            tool_input: command.hook_input(),
            tool_response,
        })
    }
}
