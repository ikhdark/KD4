use std::borrow::Cow;
use std::path::Path;

#[path = "full_suite.rs"]
mod full_suite;
pub use full_suite::FullSuiteBudget;
pub use full_suite::FullSuitePermit;

#[path = "managed_cargo_lane.rs"]
mod managed_cargo_lane;
pub use managed_cargo_lane::CargoAdmissionError;
pub use managed_cargo_lane::CargoCompilationSources;
pub use managed_cargo_lane::check_managed_cargo_admission;
pub use managed_cargo_lane::check_managed_cargo_lane;
pub use managed_cargo_lane::compilation_sources;

use super::command_search::rg_search_path_indices;
use super::command_search::rg_search_path_operands;
use super::command_search::rg_search_paths_after_separator;
use crate::command_shape::CommandInvocation;
use codex_shell_command::shell_detect::ShellType;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPreflightIssueCode {
    DirectArgvPowerShellCmdlet,
    KnownFlagTypo,
    RgLiteralGlobPath,
    PowerShellSyntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPreflightRetry {
    Argv { program: String, args: Vec<String> },
    PowerShellScript { script_body: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPreflightRejected {
    Argv(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandPreflightIssue {
    code: CommandPreflightIssueCode,
    rejected: CommandPreflightRejected,
    detail: String,
    guidance: Option<String>,
    retry: Option<CommandPreflightRetry>,
}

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

impl CommandPreflightIssue {
    fn reject(
        code: CommandPreflightIssueCode,
        rejected: CommandPreflightRejected,
        detail: String,
        guidance: Option<String>,
        retry: Option<CommandPreflightRetry>,
    ) -> Self {
        Self {
            code,
            rejected,
            detail,
            guidance,
            retry,
        }
    }

    pub fn render_for_model(&self) -> String {
        let mut rendered = format!(
            "Command rejected: `{}`\nReason: {}",
            self.rejected.render_for_model(),
            self.detail
        );
        match &self.retry {
            Some(retry) => {
                rendered.push_str("\nUse: ");
                rendered.push_str(&retry.render_for_model());
                rendered.push('.');
            }
            None => {
                if let Some(guidance) = &self.guidance {
                    rendered.push_str("\nUse: ");
                    rendered.push_str(guidance);
                }
            }
        }
        rendered
    }

    fn render_advisory_for_model(&self) -> String {
        let mut rendered = format!(
            "Command preflight advisory ({}): {}",
            self.code.tool_error_kind(),
            self.detail
        );
        if let Some(guidance) = &self.guidance {
            rendered.push_str(" To search it, ");
            rendered.push_str(guidance);
        }
        rendered.push_str(" The script is unchanged. Inspect this search's exit status and stderr; a path error is not evidence of no matches. Preserve successful results from other commands and correct only the failed search.");
        rendered
    }
}

impl CommandPreflightIssueCode {
    fn tool_error_kind(self) -> &'static str {
        match self {
            Self::DirectArgvPowerShellCmdlet => "direct_argv_powershell_cmdlet",
            Self::KnownFlagTypo => "known_flag_typo",
            Self::RgLiteralGlobPath => "rg_literal_glob_path",
            Self::PowerShellSyntax => "powershell_syntax",
        }
    }
}

impl CommandPreflightRejected {
    fn render_for_model(&self) -> String {
        match self {
            Self::Argv(argv) => truncate(&codex_shell_command::parse_command::shlex_join(argv)),
        }
    }
}

impl CommandPreflightRetry {
    fn render_for_model(&self) -> String {
        match self {
            Self::Argv { program, args } => format!(
                "program: {}, args: [{}]",
                json_string(program),
                args.iter()
                    .map(|arg| json_string(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::PowerShellScript { script_body } => {
                format!("script_body: {}", json_string(script_body))
            }
        }
    }
}


fn preflight_command_issue(
    command: &[String],
    shell_type: Option<ShellType>,
) -> Result<(), CommandPreflightIssue> {
    preflight_command_issues(command, shell_type, /*literal_glob_advisories*/ None).map(drop)
}

/// With `literal_glob_advisories`, a literal `rg` glob path is collected
/// instead of rejecting the command. A script's other commands still produce
/// useful output, and `rg` reports the missing path itself.
fn preflight_command_issues(
    command: &[String],
    shell_type: Option<ShellType>,
    mut literal_glob_advisories: Option<&mut Vec<CommandPreflightIssue>>,
) -> Result<Vec<Vec<String>>, CommandPreflightIssue> {
    let preflight_shell_type = shell_type.or_else(|| infer_direct_shell_type(command));
    if preflight_shell_type == Some(ShellType::PowerShell)
        && let Some(diagnostic) = codex_shell_command::powershell_command_syntax_error(command)
    {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::PowerShellSyntax,
            CommandPreflightRejected::Argv(command.to_vec()),
            format!(
                "PowerShell reported invalid script syntax; no command was started.\n{diagnostic}"
            ),
            Some(
                "Correct the script syntax. Changing to script_body cannot repair invalid source."
                    .into(),
            ),
            None,
        ));
    }
    // Parsing here locates commands for preflight; the target shell owns script
    // syntax and expansion. Heuristic quote/name/path checks can reject valid scripts.
    let argv_commands = argv_commands(command, preflight_shell_type).unwrap_or_default();

    for argv in &argv_commands {
        // A basename cannot prove that a native executable does not exist.
        if let Some(advisories) = literal_glob_advisories.as_deref_mut()
            && let Err(issue) = lint_direct_argv_powershell_cmdlet(argv, preflight_shell_type)
        {
            advisories.push(issue);
        }
        lint_known_flag_typos(argv)?;
        if let Err(issue) = lint_rg_literal_glob_paths(argv, preflight_shell_type) {
            match literal_glob_advisories.as_deref_mut() {
                Some(advisories) => advisories.push(issue),
                None => return Err(issue),
            }
        }
    }

    Ok(argv_commands)
}


/// A preflight refusal. Display is the unchanged model-facing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPreflightError {
    /// The typed rejection; `None` when analysis itself failed.
    pub issue: Option<CommandPreflightIssueCode>,
    message: String,
}

impl std::fmt::Display for CommandPreflightError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl CommandPreflightError {
    /// Only for handlers that return this before launching anything, so no
    /// command started either way. A typed rejection is the handler's own
    /// refusal. An analysis failure establishes no cause, so it stays `failed`
    /// and makes no retry claim.
    pub fn into_pre_launch_error(self, message: String) -> codex_tools::FunctionCallError {
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;
        let failure = match self.issue {
            None => ToolFailure::no_effects(ToolFailureCode::Failed, message),
            Some(issue) => {
                let code = match issue {
                    CommandPreflightIssueCode::PowerShellSyntax => ToolFailureCode::InvalidSyntax,
                    _ => ToolFailureCode::InvalidInput,
                };
                ToolFailure::handler_refusal(code, message, issue.tool_error_kind())
            }
        };
        codex_tools::FunctionCallError::structured(failure)
    }
}

pub async fn preflight_invocation_with_equivalent_repair_async(
    invocation: &CommandInvocation,
    command: &[String],
    shell_type: Option<ShellType>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    analyze_preflight(invocation, command, shell_type, /*advise_source_paging*/ false).await
}

async fn analyze_preflight(
    invocation: &CommandInvocation,
    command: &[String],
    shell_type: Option<ShellType>,
    advise_source_paging: bool,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    let invocation = invocation.clone();
    let command = command.to_vec();
    crate::run_blocking_command_analysis(move || {
        preflight_invocation_with_equivalent_repair_detailed(
            &invocation,
            &command,
            shell_type,
            advise_source_paging,
        )
        .map_err(|issue| CommandPreflightError {
            issue: Some(issue.code),
            message: issue.render_for_model(),
        })
    })
    .await
    .map_err(|error| CommandPreflightError {
        issue: None,
        message: format!("command preflight worker failed: {error}"),
    })?
}

pub async fn preflight_invocation_for_kd4_runtime(
    kd4_runtime: bool,
    invocation: &CommandInvocation,
    command: &[String],
    shell_type: Option<ShellType>,
    local_cwd: Option<&Path>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    if !kd4_runtime {
        return Ok(CommandPreflightOutcome {
            invocation: invocation.clone(),
            validation_invocations: vec![invocation.clone()],
            repair_notice: None,
            advisory: None,
        });
    }
    let mut outcome =
        match analyze_preflight(invocation, command, shell_type, local_cwd.is_some()).await {
            Ok(outcome) => outcome,
            Err(error) => {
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
                    crate::run_blocking_command_analysis(move || {
                        repair_rg_leaf_glob(&invocation, &cwd)
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                repaired.ok_or(error)?
            }
        };
    // Never inspect the host filesystem for a remote command.
    if let Some(cwd) = local_cwd {
        if cfg!(windows)
            && !outcome.repaired()
            && outcome
                .advisory
                .as_deref()
                .is_some_and(|notice| notice.contains("rg_literal_glob_path"))
            && shell_type.or_else(|| infer_direct_shell_type(command))
                == Some(ShellType::PowerShell)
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
    }
    Ok(outcome)
}

fn repair_powershell_rg_leaf_glob(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
) -> Option<CommandPreflightOutcome> {
    if invocation.is_argv() {
        return None;
    }
    // The existing AST classifier excludes pipelines, redirections, variables,
    // compound statements and profile-dependent interpretation. Keep the shell
    // instead of claiming native executable resolution is proven here.
    let candidate =
        codex_shell_command::powershell::parse_noprofile_powershell_command_into_direct_argv(
            command,
        )?;
    let (program, args) = candidate.argv.split_first()?;
    let repaired = repair_rg_leaf_glob(
        &CommandInvocation::Argv {
            program: program.clone(),
            args: args.to_vec(),
        },
        cwd,
    )?;
    let argv = repaired.invocation.to_direct_argv()?;
    let script = format!(
        "& {}",
        argv.iter()
            .map(|arg| format!(
                "'{}'",
                codex_shell_command::escape_powershell_single_quoted(arg)
            ))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let rewritten = match invocation {
        CommandInvocation::Script(_) => CommandInvocation::Script(script),
        CommandInvocation::PowerShellScript(_) => CommandInvocation::PowerShellScript(script),
        CommandInvocation::Argv { .. } => return None,
    };
    Some(CommandPreflightOutcome {
        validation_invocations: repaired.validation_invocations,
        repair_notice: Some(read_only_repair_notice(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            invocation,
            &rewritten,
        )),
        invocation: rewritten,
        advisory: None,
    })
}

fn repair_rg_leaf_glob(
    invocation: &CommandInvocation,
    cwd: &Path,
) -> Option<CommandPreflightOutcome> {
    let argv = invocation.to_direct_argv()?;
    if !argv.first().is_some_and(|program| is_rg_program(program))
        || !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&argv)
    {
        return None;
    }
    let indices = rg_search_path_indices(&argv)?;
    // Expand one leaf glob in place, not a global --glob that would narrow
    // other roots. The shared argument parser keeps patterns/flag values out.
    let globs = indices
        .iter()
        .copied()
        .filter(|&index| argv[index].contains('*'))
        .collect::<Vec<_>>();
    let [operand_index] = globs.as_slice() else {
        return None;
    };
    let operand = &argv[*operand_index];
    let root = cwd.canonicalize().ok()?;
    for &index in &indices {
        if index == *operand_index {
            continue;
        }
        // Preserve uncertainty rather than guessing another missing operand.
        let path = cwd.join(&argv[index]).canonicalize().ok()?;
        if !path.starts_with(&root) {
            return None;
        }
    }
    let path = Path::new(operand);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let leaf = path.file_name()?.to_str()?;
    if parent.to_str()?.contains(['*', '?', '[', ']'])
        || leaf.contains(['?', '[', ']', '{', '}'])
        || leaf.contains("**")
    {
        return None;
    }
    let pattern = glob::Pattern::new(leaf).ok()?;
    let directory = cwd.join(parent).canonicalize().ok()?;
    if !directory.starts_with(&root) {
        return None;
    }
    let mut matches = Vec::new();
    for (index, entry) in std::fs::read_dir(directory).ok()?.enumerate() {
        if index >= 4096 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        // Apply shell-style leading-dot rules to files and directories alike.
        // An excluded entry is not a match and must not veto other operands.
        if (name.starts_with('.') && !leaf.starts_with('.')) || !pattern.matches(name) {
            continue;
        }
        // Matched directories are normal rg operands. Never dereference links
        // or silently drop a matched but unsupported filesystem entry.
        let file_type = entry.file_type().ok()?;
        if !(file_type.is_file() || file_type.is_dir()) || matches.len() >= 256 {
            return None;
        }
        matches.push(parent.join(name).to_str()?.to_string());
    }
    if matches.is_empty() {
        return None;
    }
    matches.sort();
    let mut repaired_argv = argv[..*operand_index].to_vec();
    // Prevent a matched '-name' from becoming an option, including a helper.
    if *operand_index == argv.len() - 1 && !repaired_argv.iter().any(|arg| arg == "--") {
        repaired_argv.push("--".to_string());
    }
    repaired_argv.extend(matches);
    repaired_argv.extend_from_slice(&argv[*operand_index + 1..]);
    if !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&repaired_argv) {
        return None;
    }
    // Do not chain a typo fix with this expansion.
    preflight_command_issue(&repaired_argv, None).ok()?;
    let repaired = CommandInvocation::Argv {
        program: repaired_argv[0].clone(),
        args: repaired_argv[1..].to_vec(),
    };
    Some(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        repair_notice: Some(read_only_repair_notice(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            invocation,
            &repaired,
        )),
        invocation: repaired,
        advisory: None,
    })
}

fn source_paging_advisory(argv_commands: &[Vec<String>]) -> Option<&'static str> {
    let mut reads = 0;
    let mut paged = false;
    for argv in argv_commands {
        let (program, args) = argv.split_first()?;
        if program.eq_ignore_ascii_case("Get-Content") {
            // Encoding conversions, byte streams and live tails are not native
            // UTF-8 snapshot reads. Do not suggest replacing their semantics.
            if args.iter().any(|arg| {
                arg.starts_with('-')
                    && !["-LiteralPath", "-Path", "-TotalCount", "-Head"]
                        .iter()
                        .any(|allowed| arg.eq_ignore_ascii_case(allowed))
            }) {
                return None;
            }
            reads += 1;
            paged |= args.windows(2).any(|pair| {
                matches_ignore_ascii_case(&pair[0], &["-TotalCount", "-Head"])
                    && pair[1].parse::<usize>().is_ok()
            });
        } else if program.eq_ignore_ascii_case("Select-Object") {
            if args.is_empty()
                || args.len() % 2 != 0
                || !args.as_chunks::<2>().0.iter().all(|pair| {
                    matches_ignore_ascii_case(&pair[0], &["-Skip", "-First"])
                        && pair[1].parse::<usize>().is_ok()
                })
            {
                return None;
            }
            paged = true;
        } else {
            // Mixed scripts may transform data or mutate state. Leave them alone.
            return None;
        }
    }
    (reads > 0 && paged).then_some(
        "Source-read advisory: this shell read runs unchanged. For later UTF-8 reads, batch 1-based inclusive read_file line selectors (-Skip N starts at N+1); check each result and file_complete, and recover omissions from the snapshot. Keep shell-specific semantics and don't reread delivered data.",
    )
}

fn preflight_invocation_with_equivalent_repair_detailed(
    invocation: &CommandInvocation,
    command: &[String],
    shell_type: Option<ShellType>,
    advise_source_paging: bool,
) -> Result<CommandPreflightOutcome, CommandPreflightIssue> {
    // Direct argv is a single command, so rejecting it costs nothing. A script
    // runs its other commands too; discarding all of them for one literal glob
    // path forces the whole script to be regenerated.
    let mut literal_glob_advisories = Vec::new();
    let mut issue = match preflight_command_issues(
        command,
        shell_type,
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
                preflight_command_issue(&repaired_command, /*shell_type*/ None)?;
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
                && shell_type.or_else(|| infer_direct_shell_type(command))
                    == Some(ShellType::PowerShell)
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
            && shell_type.or_else(|| infer_direct_shell_type(command)).is_none())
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
            matches_ignore_ascii_case(program_name, &["rg", "rga", "grep"])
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
    preflight_command_issue(&repaired_command, /*shell_type*/ None)?;

    let repair_notice = read_only_repair_notice(issue.code, invocation, &repaired);
    Ok(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        invocation: repaired,
        repair_notice: Some(repair_notice),
        advisory: None,
    })
}

fn git_status_read_only_equivalent(invocation: &CommandInvocation) -> Option<CommandInvocation> {
    let CommandInvocation::Argv { program, args } = invocation else {
        return None;
    };
    let command = invocation.to_direct_argv()?;
    let (subcommand_index, _) =
        codex_shell_command::is_dangerous_command::find_git_subcommand(&command, &["status"])?;
    let global_args = &command[1..subcommand_index];
    let (locks_disabled, fsmonitor_disabled) = git_status_read_only_options(global_args);
    if locks_disabled && fsmonitor_disabled {
        return None;
    }

    let mut repaired_args = Vec::with_capacity(args.len() + 3);
    if !locks_disabled {
        repaired_args.push("--no-optional-locks".to_string());
    }
    // Command-line Git config values apply in order. Place the normalization
    // after the user's globals so an earlier hook setting cannot override it.
    let (global_args, subcommand_and_args) = args.split_at(subcommand_index - 1);
    repaired_args.extend_from_slice(global_args);
    if !fsmonitor_disabled {
        repaired_args.extend(["-c".to_string(), "core.fsmonitor=false".to_string()]);
    }
    repaired_args.extend_from_slice(subcommand_and_args);
    Some(CommandInvocation::Argv {
        program: program.clone(),
        args: repaired_args,
    })
}

fn git_status_read_only_options(global_args: &[String]) -> (bool, bool) {
    let mut locks_disabled = false;
    let mut fsmonitor_disabled = false;
    let mut args = global_args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (config, from_env) = match arg {
            "--no-optional-locks" => {
                locks_disabled = true;
                continue;
            }
            "-c" => (args.next(), false),
            "--config-env" => (args.next(), true),
            "-C" | "--exec-path" | "--git-dir" | "--namespace" | "--super-prefix" | "--work-tree" => {
                args.next();
                continue;
            }
            _ => arg.strip_prefix("--config-env=").map_or_else(
                || (arg.strip_prefix("-c"), false),
                |config| (Some(config), true),
            ),
        };
        if let Some(config) = config {
            let (key, value) = config.split_once('=').unwrap_or((config, ""));
            if key.eq_ignore_ascii_case("core.fsmonitor") {
                fsmonitor_disabled = !from_env && value == "false";
            }
        }
    }
    (locks_disabled, fsmonitor_disabled)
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

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
}

fn extract_cmd_command(command: &[String]) -> Option<Cow<'_, str>> {
    for (index, arg) in command.iter().skip(1).enumerate() {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("/c") || trimmed.eq_ignore_ascii_case("/k") {
            return command_tail(command, index + 2);
        }
        if let Some(script) = cmd_switch_inline_script(trimmed) {
            // Inline /c and /k start the same command-line tail as a separate
            // switch. Later launch arguments remain part of that source.
            return Some(match command_tail(command, index + 2) {
                Some(tail) => Cow::Owned(format!("{script} {tail}")),
                None => Cow::Borrowed(script),
            });
        }
    }
    None
}

fn cmd_switch_inline_script(arg: &str) -> Option<&str> {
    ["/c", "/k"].iter().find_map(|switch| {
        arg.get(..switch.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(switch))
            .then(|| arg[switch.len()..].trim_start())
            .filter(|script| !script.is_empty())
    })
}

fn command_tail(command: &[String], start: usize) -> Option<Cow<'_, str>> {
    match command.get(start..) {
        Some([]) | None => None,
        Some([script]) => Some(Cow::Borrowed(script.as_str())),
        Some(args) => Some(Cow::Owned(args.join(" "))),
    }
}

pub fn infer_direct_shell_type(command: &[String]) -> Option<ShellType> {
    let program = command.first().map(|program| program_name(program))?;
    if program.eq_ignore_ascii_case("pwsh") || program.eq_ignore_ascii_case("powershell") {
        Some(ShellType::PowerShell)
    } else if program.eq_ignore_ascii_case("cmd") || program.eq_ignore_ascii_case("cmd.exe") {
        Some(ShellType::Cmd)
    } else if program.eq_ignore_ascii_case("bash") {
        Some(ShellType::Bash)
    } else if program.eq_ignore_ascii_case("zsh") {
        Some(ShellType::Zsh)
    } else if program.eq_ignore_ascii_case("sh") {
        Some(ShellType::Sh)
    } else {
        None
    }
}

fn argv_commands(command: &[String], shell_type: Option<ShellType>) -> Option<Vec<Vec<String>>> {
    match shell_type {
        Some(ShellType::Bash | ShellType::Zsh | ShellType::Sh) => {
            codex_shell_command::bash::parse_shell_lc_plain_commands(command)
        }
        Some(ShellType::PowerShell) => {
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(command)
        }
        Some(ShellType::Cmd) => parse_cmd_plain_commands(command),
        None => {
            if command.is_empty() {
                Some(Vec::new())
            } else {
                Some(vec![command.to_vec()])
            }
        }
    }
}

pub fn rg_argv_commands(
    command: &[String],
    shell_type: Option<ShellType>,
) -> Result<Vec<Vec<String>>, String> {
    match argv_commands(command, shell_type) {
        Some(commands) => Ok(commands),
        None if command_may_invoke_rg(command) => Err(
            "`rg` search rejected because the shell command could not be parsed precisely enough to verify its search scope. Use direct argv or a statically parseable shell command."
                .to_string(),
        ),
        None => Ok(Vec::new()),
    }
}

fn command_may_invoke_rg(command: &[String]) -> bool {
    command.iter().any(|argument| {
        argument
            .split(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '|' | '&' | ';' | '(' | ')' | '{' | '}' | '<' | '>' | '"' | '\''
                    )
            })
            .map(|token| token.trim_matches([',', '`']))
            .any(is_rg_program)
    })
}

fn parse_cmd_plain_commands(command: &[String]) -> Option<Vec<Vec<String>>> {
    let script = extract_cmd_command(command)?;
    split_cmd_plain_commands(script.as_ref())
}

/// Conservative PowerShell source ownership for admission, not argv or exit
/// proof. Quoted data stays whole; only active separators and subexpressions
/// introduce possible commands. No shell process is launched.
fn possible_powershell_commands(script: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut subexpressions = Vec::new();
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == char::from(96) && quote != Some('\'') {
            if let Some(escaped) = chars.next() {
                word.push(escaped);
            }
            continue;
        }
        if ch == '<' && quote.is_none() && chars.peek() == Some(&'#') {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '#' && chars.peek() == Some(&'>') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if ch == '#' && quote.is_none() && word.is_empty() {
            for ch in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
            continue;
        }
        if ch == '$' && quote != Some('\'') && chars.peek() == Some(&'(') {
            chars.next();
            subexpressions.push(quote.take());
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
            continue;
        }
        if matches!(ch, '\'' | '"') {
            if quote == Some(ch) {
                if ch == '\'' && chars.peek() == Some(&'\'') {
                    chars.next();
                    word.push('\'');
                } else {
                    quote = None;
                }
            } else if quote.is_none() {
                quote = Some(ch);
            } else {
                word.push(ch);
            }
            continue;
        }
        if quote.is_some() {
            word.push(ch);
            continue;
        }
        if matches!(ch, ';' | '|' | '&' | '(' | ')' | '{' | '}' | '\r' | '\n') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
            if ch == ')'
                && let Some(previous) = subexpressions.pop()
            {
                quote = previous;
            }
        } else if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    for argv in &mut commands {
        if argv.first().is_some_and(|word| word.starts_with('$')) {
            if let Some(index) = argv.iter().position(|word| word == "=") {
                argv.drain(..=index);
            } else if let Some((_, value)) = argv[0].split_once('=') {
                argv[0] = value.to_owned();
            }
        }
    }
    commands
}

fn split_cmd_plain_commands(script: &str) -> Option<Vec<Vec<String>>> {
    split_cmd_commands(script, true)
}

/// Keep CMD command boundaries for possible-build admission even when shell
/// state cannot be lowered precisely. This is not an argv or environment proof.
fn possible_cmd_commands(script: &str) -> Option<Vec<Vec<String>>> {
    split_cmd_commands(script, false)
}

fn split_cmd_commands(script: &str, require_plain: bool) -> Option<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // Expansion, blocks, CALL and non-plain builtins need a native
            // grammar/state proof, not literal path or lint authority.
            '%' | '!' | '(' | ')' if require_plain => return None,
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '^' if !quoted => {
                let escaped = chars.next()?;
                if matches!(escaped, '\r' | '\n') {
                    if require_plain {
                        return None;
                    }
                    if escaped == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    continue;
                }
                word.push(escaped);
                started = true;
            }
            '<' | '>' if !quoted && require_plain => return None,
            '<' | '>' if !quoted => {
                if started {
                    if word.chars().all(|ch| ch.is_ascii_digit()) {
                        word.clear();
                    } else {
                        words.push(std::mem::take(&mut word));
                    }
                    started = false;
                }
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                skip_cmd_redirection_target(&mut chars)?;
            }
            '&' | '|' | '(' | ')' | '\r' | '\n' if !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
            }
            ch if ch.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    if require_plain
        && commands.iter().any(|argv| {
            argv.first().is_some_and(|program| {
                matches!(
                    program.to_ascii_lowercase().as_str(),
                    "call" | "for" | "if" | "rem" | "set" | "cmd"
                ) || program.starts_with('@')
            })
        })
    {
        return None;
    }
    if !require_plain {
        for argv in &mut commands {
            if let Some(program) = argv.first_mut() {
                *program = program.trim_start_matches('@').to_string();
            }
        }
    }
    Some(commands)
}

fn skip_cmd_redirection_target(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
    while chars.peek().is_some_and(|ch| matches!(*ch, ' ' | '\t')) {
        chars.next();
    }
    // Descriptor duplication, such as `2>&1`, is not a command separator.
    if chars.peek() == Some(&'&') {
        chars.next();
    }
    let mut started = false;
    let mut quoted = false;
    while let Some(&ch) = chars.peek() {
        match ch {
            '"' => quoted = !quoted,
            '^' if !quoted => {
                chars.next();
                chars.next()?;
                started = true;
                continue;
            }
            '&' | '|' | '(' | ')' | '<' | '>' | '\r' | '\n' if !quoted => break,
            ch if ch.is_whitespace() && !quoted => break,
            _ => {}
        }
        chars.next();
        started = true;
    }
    (started && !quoted).then_some(())
}

fn lint_known_flag_typos(argv: &[String]) -> Result<(), CommandPreflightIssue> {
    let Some(program) = argv.first().map(|program| program_name(program)) else {
        return Ok(());
    };
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') {
            index += 1;
            continue;
        }
        if let Some((bad, good)) = known_flag_fix(program, arg) {
            let suggested = suggested_argv(argv, index, good);
            return Err(CommandPreflightIssue::reject(
                CommandPreflightIssueCode::KnownFlagTypo,
                CommandPreflightRejected::Argv(argv.to_vec()),
                format!("`{program}` has no `{bad}` flag."),
                None,
                retry_argv_from_command(&suggested),
            ));
        }
        // Only continue through options whose arity is established. In
        // particular, a dash-prefixed regexp is data after -e/--regexp.
        if matches_ignore_ascii_case(program, &["rg", "rga", "grep"]) {
            if rg_option_consumes_next(arg) {
                index += 2;
                continue;
            }
            if !arg.starts_with("--") && arg.len() > 2 {
                let mut consumes_next = false;
                for (offset, flag) in arg[1..].char_indices() {
                    if rg_option_consumes_next(&format!("-{flag}")) {
                        consumes_next = offset + flag.len_utf8() == arg.len() - 1;
                        break;
                    }
                }
                index += if consumes_next { 2 } else { 1 };
                continue;
            }
        }
        if arg.contains('=')
            || matches!(
                arg.as_str(),
                "-n" | "-i"
                    | "-l"
                    | "-L"
                    | "-F"
                    | "-w"
                    | "-x"
                    | "-v"
                    | "-q"
                    | "--files"
                    | "--hidden"
                    | "--no-ignore"
                    | "--ignore-case"
                    | "--line-number"
                    | "--fixed-strings"
                    | "--files-with-matches"
            )
        {
            index += 1;
        } else {
            // An unknown option may consume the next argument. Let the actual
            // program interpret it instead of guessing at a later repair.
            break;
        }
    }

    Ok(())
}

fn lint_rg_literal_glob_paths(
    argv: &[String],
    shell_type: Option<ShellType>,
) -> Result<(), CommandPreflightIssue> {
    if (!cfg!(windows) && shell_type.is_none())
        || matches!(
            shell_type,
            Some(ShellType::Bash | ShellType::Zsh | ShellType::Sh)
        )
    {
        return Ok(());
    }

    // Share argument roles with search scoping so explicit patterns, short
    // option clusters, and metadata modes cannot be mistaken for path operands.
    if !argv.first().is_some_and(|program| is_rg_program(program)) {
        return Ok(());
    }
    // Name the misplaced option. Advice to use `--glob` cannot correct a
    // command that already does.
    if let Some((option, moved)) = rg_glob_option_after_separator(argv) {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            CommandPreflightRejected::Argv(argv.to_vec()),
            format!(
                "`rg` stops reading options at `--`; `{option}` after it is read as a literal path, not as an option."
            ),
            Some(
                "move the options written after `--` ahead of it, for example `rg --glob \"*.md\" -- PATTERN PATH`."
                    .to_string(),
            ),
            moved.and_then(|moved| retry_argv_from_command(&moved)),
        ));
    }
    for arg in rg_search_path_operands(&[argv.to_vec()]).unwrap_or_default() {
        if looks_like_unexpanded_glob_path(&arg) {
            let detail = match shell_type {
                Some(ShellType::PowerShell) => format!(
                    "PowerShell does not POSIX-expand native-command wildcard path arguments; `rg` receives `{arg}` as a literal path."
                ),
                Some(ShellType::Cmd) => format!(
                    "cmd does not POSIX-expand native-command wildcard path arguments; `rg` receives `{arg}` as a literal path."
                ),
                _ => format!(
                    "`rg` direct argv path arguments are not shell-expanded; `{arg}` is passed as a literal path."
                ),
            };
            return Err(CommandPreflightIssue::reject(
                CommandPreflightIssueCode::RgLiteralGlobPath,
                CommandPreflightRejected::Argv(argv.to_vec()),
                detail,
                Some(
                    "search the parent directory and pass wildcards through `--glob`, for example `rg --files .codex/skills --glob \"**/SKILL.md\"`."
                        .to_string(),
                ),
                None,
            ));
        }
    }

    Ok(())
}

/// The first glob option written after `--` whose value is a wildcard this
/// lint already treats as a literal path, so the option reading is the only
/// one that can work. With it comes the argv that moves those options ahead
/// of the separator, when every dash-prefixed path operand after it is a glob
/// or numeric match-count option with its value. Any other one may be a real
/// path, and the caller corrects the command.
fn rg_glob_option_after_separator(argv: &[String]) -> Option<(&str, Option<Vec<String>>)> {
    let (separator, paths) = rg_search_paths_after_separator(argv)?;
    let mut moved = Vec::new();
    let mut misplaced_glob = None;
    let mut all_movable = true;
    let mut position = 0;
    while let Some(&index) = paths.get(position) {
        position += 1;
        let arg = argv[index].as_str();
        if !arg.starts_with('-') {
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg, None),
        };
        // A separate dash-prefixed operand may be a literal path or
        // another option, not a glob value. Inline values are unambiguous.
        let value = inline.or_else(|| {
            paths
                .get(position)
                .filter(|&&next| next == index + 1)
                .map(|&next| argv[next].as_str())
                .filter(|value| !value.starts_with('-'))
        });
        let movable = match (flag, value) {
            ("-g" | "--glob" | "--iglob", Some(value)) => {
                if misplaced_glob.is_none() && looks_like_unexpanded_glob_path(value) {
                    misplaced_glob = Some(arg);
                }
                true
            }
            ("-m" | "--max-count", Some(value)) => {
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
            }
            _ => false,
        };
        if !movable {
            all_movable = false;
            continue;
        }
        moved.push(index);
        if inline.is_none() {
            moved.push(index + 1);
            position += 1;
        }
    }
    let option = misplaced_glob?;
    let repaired = all_movable.then(|| {
        let mut repaired = argv[..separator].to_vec();
        repaired.extend(moved.iter().map(|&index| argv[index].clone()));
        repaired.extend(
            argv.iter()
                .enumerate()
                .skip(separator)
                .filter(|(index, _)| !moved.contains(index))
                .map(|(_, arg)| arg.clone()),
        );
        repaired
    });
    Some((option, repaired))
}

fn lint_direct_argv_powershell_cmdlet(
    argv: &[String],
    shell_type: Option<ShellType>,
) -> Result<(), CommandPreflightIssue> {
    if shell_type.is_some() {
        return Ok(());
    }

    if argv
        .first()
        .is_some_and(|program| program.contains(['/', '\\']))
    {
        return Ok(());
    }

    let Some(program) = argv.first().map(|program| program_name(program)) else {
        return Ok(());
    };

    // Direct argv can legitimately target an executable whose name happens to
    // have PowerShell's Verb-Noun shape. Reject only names that are actually in
    // the cmdlet/alias allowlist; the broader shape heuristic is useful only
    // while diagnosing a script for the wrong shell.
    if is_known_powershell_cmdlet(program) || is_known_powershell_alias(program) {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::DirectArgvPowerShellCmdlet,
            CommandPreflightRejected::Argv(argv.to_vec()),
            format!(
                "`{program}` also names a PowerShell cmdlet or alias. If no native executable resolves, use explicit PowerShell source; the direct invocation is unchanged."
            ),
            None,
            Some(CommandPreflightRetry::PowerShellScript {
                script_body: powershell_join_args(argv),
            }),
        ));
    }

    Ok(())
}

fn known_flag_fix<'a>(program: &str, arg: &'a str) -> Option<(&'a str, &'static str)> {
    let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
    let program_lower = program.to_ascii_lowercase();
    let flag_lower = flag.to_ascii_lowercase();
    match (program_lower.as_str(), flag_lower.as_str()) {
        ("rg" | "rga", "--ignorecase") => Some((flag, "--ignore-case")),
        ("rg" | "rga", "--files-with-match") => Some((flag, "--files-with-matches")),
        ("grep", "--ignorecase") => Some((flag, "--ignore-case")),
        ("cargo", "--pakage") => Some((flag, "--package")),
        ("npm", "--workpace") => Some((flag, "--workspace")),
        ("pytest", "--max-fail") => Some((flag, "--maxfail")),
        ("get-childitem", "-recuse") => Some((flag, "-Recurse")),
        ("select-string", "-patern") => Some((flag, "-Pattern")),
        ("select-string", "-casesensitve") => Some((flag, "-CaseSensitive")),
        _ => None,
    }
}

fn suggested_argv(argv: &[String], index: usize, good: &str) -> Vec<String> {
    let mut suggested = argv.to_vec();
    suggested[index] = argv[index]
        .split_once('=')
        .map_or_else(|| good.to_string(), |(_, value)| format!("{good}={value}"));
    suggested
}

fn retry_argv_from_command(command: &[String]) -> Option<CommandPreflightRetry> {
    let (program, args) = command.split_first()?;
    Some(CommandPreflightRetry::Argv {
        program: program.clone(),
        args: args.to_vec(),
    })
}

fn powershell_join_args(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if is_bare_powershell_arg(arg) {
                arg.clone()
            } else {
                format!(
                    "'{}'",
                    codex_shell_command::escape_powershell_single_quoted(arg)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_bare_powershell_arg(arg: &str) -> bool {
    !arg.is_empty()
        && arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | '=' | ':'))
}

pub(super) fn is_rg_program(program: &str) -> bool {
    matches_ignore_ascii_case(program_name(program), &["rg", "rga", "ripgrep"])
}

pub(super) fn rg_option_consumes_next(arg: &str) -> bool {
    matches!(
        arg,
        "-A" | "--after-context"
            | "-B"
            | "--before-context"
            | "-C"
            | "--context"
            | "--context-separator"
            | "--color"
            | "--colors"
            | "-d"
            | "--max-depth"
            | "--maxdepth"
            | "--dfa-size-limit"
            | "-e"
            | "--regexp"
            | "-E"
            | "--encoding"
            | "--engine"
            | "-f"
            | "--file"
            | "--field-context-separator"
            | "--field-match-separator"
            | "-g"
            | "--glob"
            | "--iglob"
            | "--ignore-file"
            | "--hostname-bin"
            | "--hyperlink-format"
            | "-j"
            | "--threads"
            | "-m"
            | "--max-count"
            | "-M"
            | "--max-columns"
            | "--max-filesize"
            | "--path-separator"
            | "--pre"
            | "--pre-glob"
            | "-r"
            | "--replace"
            | "--regex-size-limit"
            | "--sort"
            | "--sortr"
            | "-t"
            | "--type"
            | "--type-add"
            | "--type-clear"
            | "-T"
            | "--type-not"
    )
}

fn looks_like_unexpanded_glob_path(arg: &str) -> bool {
    (arg.contains('*') || arg.contains('?'))
        && !arg.starts_with("http://")
        && !arg.starts_with("https://")
}

pub(super) fn program_name(program: &str) -> &str {
    let program = strip_matching_quotes(program.trim());
    let file_name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let file_name = strip_matching_quotes(file_name);
    match file_name.rsplit_once('.') {
        Some((stem, extension)) if is_windows_executable_extension(extension) => stem,
        _ => file_name,
    }
}

fn strip_matching_quotes(value: &str) -> &str {
    if value.len() < 2 {
        return value;
    }
    let bytes = value.as_bytes();
    if matches!(
        (bytes.first(), bytes.last()),
        (Some(b'"'), Some(b'"')) | (Some(b'\''), Some(b'\''))
    ) {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn is_windows_executable_extension(extension: &str) -> bool {
    matches_ignore_ascii_case(extension, &["bat", "cmd", "com", "exe"])
}

fn is_known_powershell_cmdlet(command: &str) -> bool {
    matches_ignore_ascii_case(
        command,
        &[
            "Get-ChildItem",
            "Get-Content",
            "Set-Content",
            "Select-String",
            "Remove-Item",
            "Move-Item",
            "Copy-Item",
            "New-Item",
            "Test-Path",
            "Resolve-Path",
            "Start-Process",
            "Invoke-WebRequest",
            "Invoke-RestMethod",
        ],
    )
}

fn is_known_powershell_alias(command: &str) -> bool {
    matches_ignore_ascii_case(
        command,
        &[
            "gal", "gci", "gcm", "gc", "gl", "gp", "gps", "gu", "gv", "gwmi", "ii", "irm", "iwr",
            "mi", "ni", "ri", "rvpa", "saps", "sp",
        ],
    )
}

pub(super) fn matches_ignore_ascii_case(value: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

fn truncate(value: &str) -> String {
    const MAX: usize = 240;
    if value.len() <= MAX {
        value.to_string()
    } else {
        let mut end = MAX;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &value[..end])
    }
}

