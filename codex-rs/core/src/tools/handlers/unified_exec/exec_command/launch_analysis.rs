//! Owns the read-only analyses that classify a command before anything is launched.

use std::collections::HashMap;
use std::path::Path;

use codex_command_analysis::command_preflight::preflight_invocation_in_environment;
use codex_command_analysis::command_search::rg_search_no_match_for_launch;
use codex_command_analysis::command_shape::CommandInvocation;

use crate::FunctionCallError;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::unified_exec::arguments::ExecCommandArgs;
use crate::tools::handlers::unified_exec::resolved_command::ResolvedCommand;
use crate::tools::handlers::unified_exec::resolved_command::get_command;
use crate::unified_exec::UnifiedExecContext;
use crate::validation::CommandValidation;
use crate::validation::ValidationClassification;
use crate::validation::ValidationPolicyClassification;
use crate::validation::classify_validation_invocations;

use super::launch_failure::analysis_failure;
use super::request::LaunchSite;

fn regenerate_command(issue: impl std::fmt::Display) -> String {
    format!("{issue}\nRegenerate the command and call `exec_command` again.")
}

// Match an authenticated repository runner, never an executable/display
// substring. Opaque shell sequences are not the same managed invocation.
pub(super) fn is_managed_build(
    invocation: &CommandInvocation,
    cwd: &Path,
) -> bool {
    use codex_shell_command::validation::standalone_powershell_argv;

    let argv;
    let (program, args) = match invocation {
        CommandInvocation::Argv { program, args } => (program, args.as_slice()),
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            argv = standalone_powershell_argv(script);
            let Some((program, args)) = argv.as_ref().and_then(|argv| argv.split_first()) else {
                return false;
            };
            (program, args)
        }
    };
    crate::validation::repository_runners(cwd).iter().any(|runner| {
        runner.is_rust_build_status() && runner.matches(program, args)
    })
}

pub(super) struct LaunchAnalysis {
    /// The request as it will run, after any repaired command replaced its own.
    pub(super) args: ExecCommandArgs,
    pub(super) effective_environment: HashMap<String, String>,
    pub(super) repair_notice: Option<String>,
    pub(super) command_invocation: CommandInvocation,
    pub(super) invocation_changed: bool,
    pub(super) resolved_command: ResolvedCommand,
    pub(super) shell_wrapper_is_owned: bool,
    pub(super) policy_classification: ValidationPolicyClassification,
    pub(super) policy_selection: String,
    pub(super) validation: Option<CommandValidation>,
    pub(super) validation_launch: bool,
    pub(super) search_no_match_eligible: bool,
    pub(super) managed_build: bool,
}

pub(super) enum LaunchDecision {
    Launch(Box<LaunchAnalysis>),
    /// Validation policy answers the call; nothing is launched.
    Refused(Box<dyn ToolOutput>),
}

pub(super) async fn analyze_launch(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    args: ExecCommandArgs,
    nested: bool,
) -> Result<LaunchDecision, FunctionCallError> {
    let turn = &context.turn;
    let allow_login_shell = turn.config.permissions.allow_login_shell;
    let mut args = args;
    let original_resolved_command =
        get_command(&args, Some(&site.turn_environment.shell), allow_login_shell)
            .map_err(command_argument_refusal)?;
    let original_invocation = args.command_invocation();
    if !original_invocation.is_argv() {
        codex_shell_command::PowershellAnalysisScope::select_executable(
            original_resolved_command.command[0].clone(),
        );
    }
    let policy_cwd = site.policy_cwd();
    let (mut policy_classification, mut policy_selection) =
        crate::validation::analyze_validation_policy(
            original_invocation, policy_cwd,
        )
        .await
        .map_err(|error| analysis_failure("policy", error))?;
    if let Some(reason) = policy_classification.full_dot_five_refusal() {
        return Ok(LaunchDecision::Refused(Box::new(crate::validation_task::policy_refusal(turn, reason))));
    }
    let effective_environment = context.session.services.unified_exec_manager.effective_environment(context);
    let preflight = preflight_invocation_in_environment(
        original_invocation,
        &original_resolved_command.safety_command,
        policy_cwd,
        Some(&effective_environment),
    )
    .await
    // Returned before process reservation or spawn below.
    .map_err(|issue| {
        let message = regenerate_command(&issue);
        issue.into_pre_launch_error(message)
    })?;
    let repair_notice = {
        let mut notices: Vec<_> = args.argument_notices(nested).collect();
        notices.extend(preflight.model_notice());
        (!notices.is_empty()).then(|| notices.join("\n"))
    };
    let validation_invocations = preflight.validation_invocations;
    let command_invocation = preflight.invocation;
    let invocation_changed = &command_invocation != original_invocation;
    if invocation_changed {
        (policy_classification, policy_selection) =
            crate::validation::analyze_validation_policy(
                &command_invocation, policy_cwd,
            )
            .await
            .map_err(|error| analysis_failure("policy", error))?;
        args.replace_command_invocation(&command_invocation);
    }
    let resolved_command = if invocation_changed {
        get_command(&args, Some(&site.turn_environment.shell), allow_login_shell)
            .map_err(command_argument_refusal)?
    } else {
        original_resolved_command
    };
    let validation_analysis = crate::validation::resolve_command_launch_analysis(
        &command_invocation,
        policy_cwd,
        args.validation.clone(),
    );
    let shell_wrapper_is_owned = !command_invocation.is_argv();
    let search_analysis = async {
        let command = resolved_command.safety_command.clone();
        let stdin_closed = !args.tty && !args.pipe_stdin;
        crate::tools::run_blocking_command_analysis(move || {
            rg_search_no_match_for_launch(&command, shell_wrapper_is_owned, stdin_closed)
        })
        .await
        .map_err(|error| analysis_failure("search", error))
    };
    let managed_build_analysis = async {
        use ValidationPolicyClassification::{TargetedCompilation, Tooling};
        let Some(cwd) = policy_cwd.filter(|_| {
            nested && !args.tty && !args.pipe_stdin
                && matches!(policy_classification, TargetedCompilation | Tooling)
        }) else {
            return false;
        };
        let cwd = cwd.to_path_buf();
        let invocation = command_invocation.clone();
        crate::tools::run_blocking_command_analysis(move || {
            is_managed_build(&invocation, &cwd)
        })
        .await
        .unwrap_or(false)
    };
    // Pure launch analyses share inputs but not results. Join them before
    // applying observation/approval policy; no process starts in this phase.
    let (validation_result, search_no_match_eligible, managed_build) =
        tokio::join!(validation_analysis, search_analysis, managed_build_analysis);
    let (validation, long_running) = validation_result
        .map_err(|error| analysis_failure("validation", error))?;
    args.apply_validation_observation_policy(
        long_running || validation
            .as_ref()
            .is_some_and(CommandValidation::is_validation),
    );
    let validation_launch = validation.is_some()
            || matches!(
                classify_validation_invocations(&validation_invocations),
                ValidationClassification::Validation { .. }
            ) || policy_classification.is_validation();
    let search_no_match_eligible = if validation_launch {
        false
    } else {
        search_no_match_eligible? && CommandAttemptKey::plain_search_environment(&effective_environment)
    };
    Ok(LaunchDecision::Launch(Box::new(LaunchAnalysis {
        args,
        effective_environment,
        repair_notice,
        command_invocation,
        invocation_changed,
        resolved_command,
        shell_wrapper_is_owned,
        policy_classification,
        policy_selection,
        validation,
        validation_launch,
        search_no_match_eligible,
        managed_build,
    })))
}
