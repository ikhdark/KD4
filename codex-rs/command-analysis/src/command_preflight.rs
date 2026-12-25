//! The order in which repairs and lints run.

use std::path::Path;

use crate::command_shape::CommandInvocation;
pub use crate::command_syntax::CommandSyntax;
pub use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::is_rg_or_grep;
use crate::command_syntax::is_rg_program;
use crate::command_syntax::matches_ignore_ascii_case;
use crate::command_syntax::program_name;
pub use crate::command_syntax::rg_argv_commands;
pub use crate::full_suite::FullSuiteBudget;
pub use crate::full_suite::FullSuitePermit;
pub use crate::managed_cargo_lane::CargoAdmissionError;
pub use crate::managed_cargo_lane::CargoCompilationSources;
pub use crate::managed_cargo_lane::cargo_operation;
pub use crate::managed_cargo_lane::cargo_package_scope;
pub use crate::managed_cargo_lane::check_managed_cargo_admission;
pub use crate::managed_cargo_lane::compilation_sources;

mod cargo_registry;
pub(crate) mod formatter;
mod git_status;
mod issue;
mod lints;
mod local_read;
mod rg_leaf_glob;
mod source_paging;
mod sqlite;

use lints::preflight_command_issue;
use lints::preflight_command_issues;
pub use issue::CommandPreflightError;
pub use issue::CommandPreflightIssueCode;
pub use issue::CommandPreflightRejected;
pub use issue::CommandPreflightRetry;
use git_status::git_status_read_only_equivalent;
use issue::CommandPreflightIssue;
use issue::truncate;
use local_read::repair_local_read;
use rg_leaf_glob::LeafResolution;
use rg_leaf_glob::local_search_path;
use rg_leaf_glob::powershell_invocation;
use rg_leaf_glob::repair_powershell_rg_leaf_glob;
use rg_leaf_glob::resolve_rg_leaf_glob;
use source_paging::source_paging_advisory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPreflightOutcome {
    pub invocation: CommandInvocation,
    /// Authority keeps each complete invocation, not flattened script stages.
    pub validation_invocations: Vec<CommandInvocation>,
    pub repair_notice: Option<String>,
    /// Explains a likely mistake in a script that still runs unchanged. It
    /// never admits the command as repaired.
    pub advisory: Option<String>,
}

impl CommandPreflightOutcome {
    pub fn repaired(&self) -> bool {
        self.repair_notice.is_some()
    }

    pub fn model_notice(&self) -> Option<String> {
        match (&self.repair_notice, &self.advisory) {
            (Some(repair), Some(advisory)) => Some(format!("{repair}\n{advisory}")),
            (repair, advisory) => repair.clone().or_else(|| advisory.clone()),
        }
    }
}

/// Whether `rg` may load a configuration file. An unknown environment may.
fn rg_may_load_config(environment: Option<&std::collections::HashMap<String, String>>) -> bool {
    environment.is_none_or(|env| {
        codex_utils_pty::environment_receipt::prepared_environment_value(
            env, "RIPGREP_CONFIG_PATH",
        )
        .is_some_and(|value| !value.is_empty())
    })
}

async fn analyze_preflight(
    invocation: &CommandInvocation,
    command: &[String],
    local_cwd: Option<&Path>,
    environment: Option<&std::collections::HashMap<String, String>>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    let rg_configured = rg_may_load_config(environment);
    let registry = environment.and_then(|env| cargo_registry::candidate(invocation, command, env));
    let formatter = environment.and_then(|env| formatter::candidate(invocation, env));
    let invocation = invocation.clone();
    let command = command.to_vec();
    let cwd = local_cwd.map(Path::to_path_buf);
    crate::run_blocking_command_analysis(move || {
        let outcome = preflight_invocation_with_equivalent_repair_detailed(
            &invocation,
            &command,
            cwd.is_some(),
        )
        .map_err(|issue| CommandPreflightError {
            issue: Some(issue.code),
            message: issue.render_for_model(),
        })?;
        if cfg!(windows)
            && let Some(cwd) = cwd.as_deref()
            && outcome.invocation == invocation
            && !outcome.repaired()
            && let Some(repaired) = (if let Some(registry) = registry {
                registry.repair(&invocation, cwd)
            } else if let Some(formatter) = formatter {
                formatter.select(&invocation, &command, cwd)?
            } else {
                repair_local_read(&invocation, &command, cwd, rg_configured)
            })
        {
            return Ok(repaired);
        }
        Ok(outcome)
    })
    .await
    .map_err(|error| CommandPreflightError {
        issue: None,
        message: format!("command preflight worker failed: {error}"),
    })?
}

pub async fn preflight_invocation_in_environment(
    invocation: &CommandInvocation,
    command: &[String],
    local_cwd: Option<&Path>,
    environment: Option<&std::collections::HashMap<String, String>>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    let mut outcome =
        match analyze_preflight(invocation, command, local_cwd, environment).await {
            Ok(outcome) => outcome,
            Err(mut error) => {
                // Windows cannot name a literal '*' file. Expand only a bounded,
                // single-directory, read-only argv search; scripts retain their
                // advisory so pipelines, expansion and side effects are untouched.
                let repaired = if error.issue == Some(CommandPreflightIssueCode::RgLiteralGlobPath)
                    && cfg!(windows)
                    && let Some(cwd) = local_cwd
                    && invocation.is_argv()
                {
                    let invocation = invocation.clone();
                    let cwd = cwd.to_path_buf();
                    let rg_configured = rg_may_load_config(environment);
                    match crate::run_blocking_command_analysis(move || {
                        resolve_rg_leaf_glob(&invocation, &cwd, rg_configured)
                    }).await {
                        Ok(Some(LeafResolution::Repair(outcome))) => Some(outcome),
                        Ok(Some(LeafResolution::Advice(note))) => {
                            // Keep the entire resolution or only the original guidance.
                            if error.message.len() + note.len() <= 4096 {
                                error.message.push_str(&note);
                            }
                            None
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                repaired.ok_or(error)?
            }
        };
    // Never inspect the host filesystem for a remote command.
    if let Some(cwd) = local_cwd
        && cfg!(windows)
        && !outcome.repaired()
        && outcome
            .advisory
            .as_deref()
            .is_some_and(|notice| notice.contains("rg_literal_glob_path"))
        && direct_shell_syntax(command) == Some(CommandSyntax::PowerShell)
    {
        let invocation = invocation.clone();
        let command = command.to_vec();
        let cwd = cwd.to_path_buf();
        if let Ok(Some(repaired)) = crate::run_blocking_command_analysis(move || {
            repair_powershell_rg_leaf_glob(&invocation, &command, &cwd)
        })
        .await
        {
            outcome = repaired;
        }
    }
    Ok(outcome)
}

/// `is_known_safe_direct_argv` wants a leading `--no-config`. When no
/// configuration can load, a copy carrying it proves the same behavior.
fn rg_glob_repair_is_safe(argv: &[String], rg_configured: bool) -> bool {
    use codex_shell_command::is_safe_command::is_known_safe_direct_argv;

    if is_known_safe_direct_argv(argv) {
        return true;
    }
    // The shared classifier admits `--pre-glob`, which only serves `--pre`.
    if rg_configured
        || argv.iter().any(|arg| arg == "--pre-glob" || arg.starts_with("--pre-glob="))
    {
        return false;
    }
    let mut guarded = argv.to_vec();
    guarded.insert(1, "--no-config".to_string());
    is_known_safe_direct_argv(&guarded)
}

fn preflight_invocation_with_equivalent_repair_detailed(
    invocation: &CommandInvocation,
    command: &[String],
    advise_source_paging: bool,
) -> Result<CommandPreflightOutcome, CommandPreflightIssue> {
    // Direct argv is a single command, so rejecting it costs nothing. A script
    // runs its other commands too; discarding all of them for one literal glob
    // path forces the whole script to be regenerated.
    let mut literal_glob_advisories = Vec::new();
    let mut issue = match preflight_command_issues(
        command,
        (!invocation.is_argv()).then_some(&mut literal_glob_advisories),
    ) {
        Ok(argv_commands) => {
            if let Some(repaired) = git_status_read_only_equivalent(invocation) {
                let Some(repaired_command) = repaired.to_direct_argv() else {
                    return Ok(CommandPreflightOutcome {
                        invocation: invocation.clone(),
                        validation_invocations: vec![invocation.clone()],
                        repair_notice: None,
                        advisory: None,
                    });
                };
                preflight_command_issue(&repaired_command)?;
                return Ok(CommandPreflightOutcome {
                    // Status is already valid. Disabling optional locks and
                    // fsmonitor is normalization, not a retry-admission bypass.
                    repair_notice: None,
                    advisory: None,
                    validation_invocations: vec![repaired.clone()],
                    invocation: repaired,
                });
            }
            let mut advisories = literal_glob_advisories
                .iter()
                .map(CommandPreflightIssue::render_advisory_for_model)
                .collect::<Vec<_>>();
            // These stages are for advice only; validation and execution still
            // receive the complete original invocation.
            if advise_source_paging
                && direct_shell_syntax(command) == Some(CommandSyntax::PowerShell)
                && let Some(notice) = source_paging_advisory(&argv_commands)
            {
                advisories.push(notice.to_string());
            }
            let advisory = (!advisories.is_empty()).then(|| advisories.join("\n"));
            return Ok(CommandPreflightOutcome {
                invocation: invocation.clone(),
                validation_invocations: vec![invocation.clone()],
                repair_notice: None,
                advisory,
            });
        }
        Err(issue) => issue,
    };

    // A repair is execution-safe only for direct argv. Rewriting a script could
    // discard pipelines, redirection, variable expansion, or a later mutating
    // command even when the first parsed argv happens to look read-only.
    let exact_direct_argv = invocation.to_direct_argv();
    if !matches!(&issue.rejected, CommandPreflightRejected::Argv(argv)
        if exact_direct_argv.as_ref() == Some(argv) && argv.as_slice() == command
            && direct_shell_syntax(command).is_none())
    {
        // The leaf is not a retry for its wrapper, streams or other stages.
        // Issues without a leaf retry (script syntax, glob paths) keep their
        // own remediation.
        if issue.retry.take().is_some() {
            issue.guidance = Some(
                "Correct the flag in the original invocation, preserving its shell and all stages."
                    .into(),
            );
        }
        return Err(issue);
    }

    // Keep shell conversion as retry advice: the caller's shell, environment,
    // and login settings are not bound by this direct-argv preflight.
    let Some(CommandPreflightRetry::Argv { program, args }) = issue.retry.as_ref() else {
        return Err(issue);
    };
    let program_name = program_name(program);
    let read_only_equivalent = match issue.code {
        CommandPreflightIssueCode::KnownFlagTypo => {
            is_rg_or_grep(program_name)
        }
        // The only glob-path retry reorders options the command already has.
        CommandPreflightIssueCode::RgLiteralGlobPath => is_rg_program(program),
        _ => false,
    };
    if !read_only_equivalent {
        return Err(issue);
    }

    let repaired = CommandInvocation::Argv {
        program: program.clone(),
        args: args.clone(),
    };
    let Some(repaired_command) = repaired.to_direct_argv() else {
        return Err(issue);
    };
    // Search executables can also launch helpers (for example rg --pre).
    // Verify the complete repaired argv before automatically executing it.
    if !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&repaired_command) {
        return Err(issue);
    }
    // One repair is the hard limit. If the repaired command has another issue,
    // reject it rather than chaining mechanical transformations.
    preflight_command_issue(&repaired_command)?;

    let repair_notice = read_only_repair_notice(issue.code, invocation, &repaired);
    Ok(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        invocation: repaired,
        repair_notice: Some(repair_notice),
        advisory: None,
    })
}

fn read_only_repair_notice(
    code: CommandPreflightIssueCode,
    original: &CommandInvocation,
    repaired: &CommandInvocation,
) -> String {
    format!(
        "Command preflight applied one read-only equivalent repair ({}) before execution.\nOriginal: {}\nExecuted: {}",
        code.tool_error_kind(),
        truncate(&original.display_command()),
        truncate(&repaired.display_command())
    )
}
