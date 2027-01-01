//! Owns the read-only analyses that classify a command before anything is launched.

use std::collections::HashMap;

use codex_command_analysis::checks::CommandChecks;
use codex_command_analysis::command_preflight::preflight_invocation_in_environment;
use codex_command_analysis::command_search::rg_search_no_match_for_launch;
use codex_command_analysis::command_search::script_ends_with_rg_search;
use codex_command_analysis::command_shape::CommandInvocation;
use codex_command_analysis::launch::launch_contents;
use codex_command_analysis::launch::refusal;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::LaunchContents;

use crate::FunctionCallError;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::unified_exec::arguments::ExecCommandArgs;
use crate::tools::handlers::unified_exec::resolved_command::ResolvedCommand;
use crate::tools::handlers::unified_exec::resolved_command::get_command;
use crate::unified_exec::UnifiedExecContext;

use super::launch_failure::analysis_failure;
use super::policy_refusal::policy_refusal;
use super::request::LaunchSite;

const GIT_PROMPT: &str = "GIT_TERMINAL_PROMPT";

fn regenerate_command(issue: impl std::fmt::Display) -> String {
    format!("{issue}\nRegenerate the command and call `exec_command` again.")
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
    pub(super) contents: LaunchContents,
    pub(super) checks: Option<CommandChecks>,
    pub(super) search_no_match_eligible: bool,
    /// Exit 1 of the script is the answer of its last search. Unlike the field above, this says
    /// nothing about how long the script runs.
    pub(super) ends_with_search: bool,
    pub(super) managed_build: bool,
}

pub(super) enum LaunchDecision {
    Launch(Box<LaunchAnalysis>),
    /// The call is answered and nothing is launched.
    Refused(Box<dyn ToolOutput>),
}

/// The repository's managed Rust build, alone: anything beside it is another launch.
fn is_managed_build(contents: &LaunchContents) -> bool {
    matches!(contents.commands.as_slice(), [found] if found.place.managed
        && (found.class.only_compiles() || found.class == CommandClass::Tooling))
}

pub(super) async fn analyze_launch(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    mut args: ExecCommandArgs,
    nested: bool,
) -> Result<LaunchDecision, FunctionCallError> {
    let turn = &context.turn;
    let allow_login_shell = turn.config.permissions.allow_login_shell;
    let original_resolved_command =
        get_command(&args, Some(&site.turn_environment.shell), allow_login_shell)
            .map_err(command_argument_refusal)?;
    let original_invocation = args.command_invocation();
    if !original_invocation.is_argv() {
        codex_shell_command::PowershellAnalysisScope::select_executable(
            original_resolved_command.command[0].clone(),
        );
    }
    let cwd = site.native_cwd.as_path();
    let mut effective_environment = context.session.services.unified_exec_manager.effective_environment(context);
    if !args.tty && !effective_environment.keys().any(|key| key.eq_ignore_ascii_case(GIT_PROMPT)) {
        // Nobody can answer a prompt without a terminal, so Git would wait for it.
        effective_environment.insert(GIT_PROMPT.to_owned(), "0".to_owned());
    }
    let preflight = preflight_invocation_in_environment(
        original_invocation,
        &original_resolved_command.safety_command,
        cwd,
        &effective_environment,
    )
    .await
    // Returned before process reservation or spawn below.
    .map_err(|issue| {
        let message = regenerate_command(&issue);
        issue.into_pre_launch_error(message)
    })?;
    let repair_notice = {
        let mut notices: Vec<_> = args.argument_notices().collect();
        notices.extend(preflight.model_notice());
        (!notices.is_empty()).then(|| notices.join("\n"))
    };
    let command_invocation = preflight.invocation;
    let contents = launch_contents(&command_invocation, cwd)
        .await
        .map_err(|error| analysis_failure("contents", error))?;
    if let Some(reason) = refusal(&contents, cwd, site.turn_environment.native_cwd()).await {
        return Ok(LaunchDecision::Refused(Box::new(policy_refusal(reason))));
    }
    let invocation_changed = &command_invocation != original_invocation;
    let resolved_command = if invocation_changed {
        args.replace_command_invocation(&command_invocation);
        get_command(&args, Some(&site.turn_environment.shell), allow_login_shell)
            .map_err(command_argument_refusal)?
    } else {
        original_resolved_command
    };
    let shell_wrapper_is_owned = !command_invocation.is_argv();
    let (search_no_match_eligible, ends_with_search) = {
        let command = resolved_command.safety_command.clone();
        let stdin_closed = !args.tty && !args.pipe_stdin;
        let plain_environment = CommandAttemptKey::plain_search_environment(&effective_environment);
        let script_contents = (plain_environment && shell_wrapper_is_owned && stdin_closed)
            .then(|| contents.commands.clone());
        let (sole, last) = crate::tools::run_blocking_command_analysis(move || {
            let sole = rg_search_no_match_for_launch(&command, shell_wrapper_is_owned, stdin_closed);
            (sole, script_contents.is_some_and(|contents| script_ends_with_rg_search(&command, &contents)))
        })
        .await
        .map_err(|error| analysis_failure("search", error))?;
        (sole && plain_environment, last)
    };
    if contents.commands.iter().any(|found| found.class.is_check() || found.class == CommandClass::Tooling) {
        args.allow_long_run();
    }
    let managed_build = nested && !args.tty && !args.pipe_stdin && is_managed_build(&contents);
    let checks = CommandChecks::of(&contents, cwd);
    Ok(LaunchDecision::Launch(Box::new(LaunchAnalysis {
        args,
        effective_environment,
        repair_notice,
        command_invocation,
        invocation_changed,
        resolved_command,
        shell_wrapper_is_owned,
        contents,
        checks,
        search_no_match_eligible,
        ends_with_search,
        managed_build,
    })))
}
