//! Owns how a command may hold the workspace lease.

use super::command_basename;
use super::format_check::is_read_only_format_command;
use codex_shell_command::launch::checks_without_touching_sources;

use super::git_reads::git_argv_is_read_only;
use super::git_reads::git_argv_only_observes;
use super::git_reads::git_subcommand;
use super::normalized_command_tokens;
use super::simple_wrapped_script_argv;
use super::unwrap_command_tokens;

/// How a command may hold the workspace lease while it runs. Ordered so that a
/// script takes the access of its least proven command.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CommandWorkspaceAccess {
    /// Argv alone proves a reader, so it also escapes mutation tracking.
    ReadOnly,
    /// Argv asks for contents or for a test, build, check or lint. Git or
    /// ripgrep configuration and the checked code can still write something that
    /// argv cannot rule out. It may overlap other readers; mutation tracking
    /// keeps treating it as unproven. Never launch approval.
    Observes,
    /// No proof: exclusive lease, tracked as a possible writer.
    Unproven,
}

impl CommandWorkspaceAccess {
    pub fn shares_lease(self) -> bool {
        self != Self::Unproven
    }

    /// A reader, a test, a build or a check can run again whatever became of its last run.
    pub fn repeatable(self) -> bool {
        self != Self::Unproven
    }
}

pub fn command_workspace_access(command: &[String]) -> CommandWorkspaceAccess {
    workspace_access(command, true)
}

fn workspace_access(command: &[String], direct: bool) -> CommandWorkspaceAccess {
    let command = crate::command_preflight::formatter::rustup_child(command).unwrap_or(command);
    // Preserve shell syntax and quoted arguments before considering individual
    // executables. A read-only git command must not hide a later write or redirect.
    if let Some((_, script)) = codex_shell_command::bash::extract_bash_command(command) {
        return codex_shell_command::bash::parse_shell_script_into_commands(script).map_or(
            CommandWorkspaceAccess::Unproven,
            |commands| {
                commands
                    .iter()
                    .map(|argv| workspace_access(argv, false))
                    .max()
                    .unwrap_or(CommandWorkspaceAccess::ReadOnly)
            },
        );
    }
    let normalized = normalized_command_tokens(command);
    let unwrapped = unwrap_command_tokens(&normalized);
    if codex_shell_command::is_safe_command::is_known_safe_command(command)
        || is_direct_file_read_command(command, unwrapped)
        || is_read_only_format_command(command, unwrapped, direct)
    {
        return CommandWorkspaceAccess::ReadOnly;
    }
    let powershell = powershell_workspace_access(command);
    if powershell.shares_lease() {
        return powershell;
    }
    if command.first().is_some_and(|program| {
        matches!(
            command_basename(&program.to_ascii_lowercase()),
            "bash" | "sh" | "zsh" | "pwsh" | "powershell" | "cmd"
        )
    }) {
        // The shell-aware readers above did not establish that the full script
        // is read-only. Do not classify it from a flattened argv prefix.
        return CommandWorkspaceAccess::Unproven;
    }
    // Only a proven reader may escape mutation tracking. Classify specific
    // writers separately in is_known_mutating_argv, not from flattened tokens.
    if git_subcommand(unwrapped)
        .is_some_and(|subcommand| git_argv_is_read_only(command, subcommand, true))
    {
        CommandWorkspaceAccess::ReadOnly
    } else if codex_shell_command::is_safe_command::plain_rg_status_candidate(command)
        || git_argv_only_observes(command)
        || command.split_first().is_some_and(|(program, args)| checks_without_touching_sources(program, args))
    {
        CommandWorkspaceAccess::Observes
    } else {
        CommandWorkspaceAccess::Unproven
    }
}

fn is_direct_file_read_command(command: &[String], unwrapped: &[String]) -> bool {
    if !matches!(unwrapped, [program, paths @ ..] if program == "type" && !paths.is_empty()) {
        return false;
    }
    let Some(program) = command.first().map(|token| command_basename(token)) else {
        return false;
    };
    if !program.eq_ignore_ascii_case("cmd") {
        return false;
    }
    // AutoRun and environment/delayed expansion can execute commands not
    // present in the literal `type` script. Only the plain /d form is proven.
    command
        .get(1)
        .is_some_and(|arg| arg.eq_ignore_ascii_case("/d"))
        && command
            .get(2)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/c"))
        && simple_wrapped_script_argv(command).is_some()
}

fn powershell_workspace_access(command: &[String]) -> CommandWorkspaceAccess {
    // The safety check and this consumer share the cached native AST parse.
    // Never reinterpret quoted source with a second shell tokenizer.
    codex_shell_command::powershell::parse_powershell_command_into_plain_commands(command)
        .and_then(|commands| {
            commands
                .iter()
                .map(|argv| {
                    let Some(program) = argv.first().map(|word| word.to_ascii_lowercase()) else {
                        return CommandWorkspaceAccess::Unproven;
                    };
                    if matches!(program.as_str(), "get-command" | "gcm") {
                        return CommandWorkspaceAccess::Unproven;
                    }
                    if codex_shell_command::is_safe_command::is_safe_powershell_words(argv)
                || matches!(program.as_str(),
                    "compare-object" | "convertfrom-json" | "convertto-json"
                    | "format-list" | "fl" | "format-table" | "ft"
                    | "get-date" | "get-member" | "get-variable" | "get-filehash"
                    | "get-process" | "join-path" | "out-string" | "out-null"
                    | "sort-object" | "group-object" | "split-path"
                    | "write-information" | "write-verbose" | "write-warning"
                    | "where-object" | "where" | "?")
                // The AST parser admits only pure script blocks and removes
                // them from semantic argv. Member-invocation forms stay opaque.
                || (matches!(program.as_str(), "foreach-object" | "%") && argv.len() == 1)
                    {
                        return CommandWorkspaceAccess::ReadOnly;
                    }
                    workspace_access(argv, false)
                })
                .max()
        })
        .unwrap_or(CommandWorkspaceAccess::Unproven)
}
