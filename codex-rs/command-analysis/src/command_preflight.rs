use std::path::Path;

use crate::command_search::rg_search_path_indices;
use crate::command_shape::CommandInvocation;
pub use crate::command_syntax::CommandSyntax;
pub use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::is_rg_program;
use crate::command_syntax::matches_ignore_ascii_case;
use crate::command_syntax::program_name;
pub use crate::command_syntax::rg_argv_commands;
pub use crate::full_suite::FullSuiteBudget;
pub use crate::full_suite::FullSuitePermit;
pub use crate::managed_cargo_lane::CargoAdmissionError;
pub use crate::managed_cargo_lane::CargoCompilationSources;
pub use crate::managed_cargo_lane::cargo_operation;
pub use crate::managed_cargo_lane::check_managed_cargo_admission;
pub use crate::managed_cargo_lane::check_managed_cargo_lane;
pub use crate::managed_cargo_lane::compilation_sources;

mod cargo_registry;
pub(crate) mod formatter;
mod lints;
mod sqlite;

use lints::preflight_command_issue;
use lints::preflight_command_issues;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPreflightIssueCode {
    CargoRegistryHome,
    DirectArgvPowerShellCmdlet,
    KnownFlagTypo,
    RgLiteralGlobPath,
    RgRustModulePath,
    SqliteOrderBy,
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
        rendered.push_str(" The script is unchanged. Inspect this search's exit status and stderr; ");
        rendered.push_str(crate::command_search::RG_PATH_ERROR_NOTE);
        rendered.push_str(" Preserve successful results from other commands and correct only the failed search.");
        rendered
    }
}

impl CommandPreflightIssueCode {
    fn tool_error_kind(self) -> &'static str {
        match self {
            Self::CargoRegistryHome => "cargo_registry_home",
            Self::DirectArgvPowerShellCmdlet => "direct_argv_powershell_cmdlet",
            Self::KnownFlagTypo => "known_flag_typo",
            Self::RgLiteralGlobPath => "rg_literal_glob_path",
            Self::RgRustModulePath => "rg_rust_module_path",
            Self::SqliteOrderBy => "sqlite_order_by",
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
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    analyze_preflight(invocation, command, None, None).await
}

async fn analyze_preflight(
    invocation: &CommandInvocation,
    command: &[String],
    local_cwd: Option<&Path>,
    environment: Option<&std::collections::HashMap<String, String>>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    let rg_configured = command.first().is_some_and(|image| is_rg_program(image))
        && environment.is_none_or(|env| {
            codex_utils_pty::environment_receipt::prepared_environment_value(
                env, "RIPGREP_CONFIG_PATH",
            )
            .is_some_and(|value| !value.is_empty())
        });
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

pub async fn preflight_invocation(
    invocation: &CommandInvocation,
    command: &[String],
    local_cwd: Option<&Path>,
) -> Result<CommandPreflightOutcome, CommandPreflightError> {
    preflight_invocation_in_environment(invocation, command, local_cwd, None).await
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
                    match crate::run_blocking_command_analysis(move || {
                        resolve_rg_leaf_glob(&invocation, &cwd)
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

/// Only normalize literal operands. The rewritten invocation still goes through
/// validation, permission checks and executable resolution at the launch owner.
fn repair_local_read(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
    rg_configured: bool,
) -> Option<CommandPreflightOutcome> {
    let CommandInvocation::Argv { program, args } = invocation else {
        return None;
    };
    let (image, operands) = command.split_first()?;
    if image != program || operands != args {
        return None;
    }
    let (code, index, value, detail) = if matches_ignore_ascii_case(program, &["rg", "rg.exe"]) {
        let (index, path) = crate::command_search::rg_module_operand(command, cwd, rg_configured)?;
        let change = format!("{} -> {}", json_string(&command[index]), json_string(&path));
        (
            CommandPreflightIssueCode::RgRustModulePath,
            index - 1,
            path,
            change,
        )
    } else if matches_ignore_ascii_case(program, &["sqlite3", "sqlite3.exe"]) {
        let [mode, database, query] = args.as_slice() else {
            return None;
        };
        if mode != "-readonly" || database.is_empty() || database.starts_with('-') {
            return None;
        }
        let (query, change) = sqlite::qualify_order_by(query)?;
        (CommandPreflightIssueCode::SqliteOrderBy, 2, query, change)
    } else {
        return None;
    };
    let mut args = args.clone();
    args[index] = value;
    let repaired = CommandInvocation::Argv {
        program: program.clone(),
        args,
    };
    preflight_command_issue(&repaired.to_direct_argv()?).ok()?;
    Some(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        invocation: repaired,
        repair_notice: Some(format!(
            "Command preflight repaired a read operand ({}): {detail}",
            code.tool_error_kind()
        )),
        advisory: None,
    })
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
    // Script advisers cannot consume leaf observations; avoid probing the
    // directory unless this command is eligible for equivalent repair.
    if !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&candidate.argv) {
        return None;
    }
    let (program, args) = candidate.argv.split_first()?;
    let LeafResolution::Repair(repaired) = resolve_rg_leaf_glob(
        &CommandInvocation::Argv {
            program: program.clone(),
            args: args.to_vec(),
        },
        cwd,
    )? else { return None; };
    let argv = repaired.invocation.to_direct_argv()?;
    let rewritten = powershell_invocation(invocation, &argv)?;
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

fn powershell_invocation(
    invocation: &CommandInvocation,
    argv: &[String],
) -> Option<CommandInvocation> {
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
    Some(match invocation {
        CommandInvocation::Script(_) => CommandInvocation::Script(script),
        CommandInvocation::PowerShellScript(_) => CommandInvocation::PowerShellScript(script),
        CommandInvocation::Argv { .. } => return None,
    })
}

enum LeafResolution {
    Repair(CommandPreflightOutcome),
    Advice(String),
}

fn local_search_path(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::{Component, Prefix};

    // A containment check after canonicalization alone can contact a share.
    if !path.is_absolute() || !matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return None;
    }
    path.canonicalize().ok()
}

fn resolve_rg_leaf_glob(
    invocation: &CommandInvocation,
    cwd: &Path,
) -> Option<LeafResolution> {
    let argv = invocation.to_direct_argv()?;
    if !argv.first().is_some_and(|program| is_rg_program(program))
        || lints::rg_glob_option_after_separator(&argv).is_some()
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
    let root = local_search_path(cwd)?;
    for &index in &indices {
        if index == *operand_index {
            continue;
        }
        // Preserve uncertainty rather than guessing another missing operand.
        let path = local_search_path(&cwd.join(&argv[index]))?;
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
    let parent_text = parent.to_str()?;
    // Path::file_name drops trailing separators and normalizes a final ".".
    // A directory-only operand must never expand to ordinary files.
    if operand.rsplit(['/', '\\']).next() != Some(leaf)
        || codex_utils_absolute_path::has_path_wildcards(parent_text)
        || parent_text.contains(['[', ']'])
        || leaf.contains(['?', '[', ']', '{', '}'])
        || leaf.contains("**")
    {
        return None;
    }
    let pattern = glob::Pattern::new(leaf).ok()?;
    let directory = local_search_path(&cwd.join(parent))?;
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
        return Some(LeafResolution::Advice(
            "\nNo matching leaf in the inspected directory. Do not drop that root silently.".into(),
        ));
    }
    matches.sort();
    // Explicit roots are useful even when configuration prevents automatic
    // repair. Never inject --no-config or turn advice into an approved retry.
    if !codex_shell_command::is_safe_command::is_known_safe_direct_argv(&argv) {
        let paths = serde_json::to_string(&matches).ok()?;
        if paths.len() > 2048 { return None; }
        return Some(LeafResolution::Advice(format!(
            "\nObserved paths for the wildcard: {paths}. Keep other roots and flags intact. No command was run."
        )));
    }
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
    preflight_command_issue(&repaired_argv).ok()?;
    let repaired = CommandInvocation::Argv {
        program: repaired_argv[0].clone(),
        args: repaired_argv[1..].to_vec(),
    };
    Some(LeafResolution::Repair(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        repair_notice: Some(read_only_repair_notice(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            invocation,
            &repaired,
        )),
        invocation: repaired,
        advisory: None,
    }))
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
    preflight_command_issue(&repaired_command)?;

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

