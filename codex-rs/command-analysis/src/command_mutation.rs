//! Read-only versus mutating classification of shell commands, from argv
//! tokens alone. codex-core's turn diff tracker and tool history consume it.

mod format_check;
mod git_reads;
mod output_redirect;
mod workspace_access;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
pub use git_reads::command_is_read_only_git;
pub use git_reads::command_reads_repository_history;
pub use workspace_access::CommandWorkspaceAccess;
pub use workspace_access::command_workspace_access;
use format_check::is_format_only_tokens;
use git_reads::git_subcommand;
use output_redirect::RedirectSyntax;
use output_redirect::has_shell_output_redirect;
use output_redirect::shell_filter_tokens;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandMutation {
    ReadOnly,
    KnownMutation { paths: Option<BTreeSet<PathBuf>> },
    Uncertain,
}

impl CommandMutation {
    pub fn may_have_mutated(&self) -> bool {
        !matches!(self, Self::ReadOnly)
    }

    pub fn paths(&self) -> Option<&BTreeSet<PathBuf>> {
        match self {
            Self::KnownMutation { paths } => paths.as_ref(),
            Self::ReadOnly | Self::Uncertain => None,
        }
    }
}

impl From<bool> for CommandMutation {
    fn from(possible_mutation: bool) -> Self {
        if possible_mutation {
            Self::Uncertain
        } else {
            Self::ReadOnly
        }
    }
}

fn unwrap_command_tokens(tokens: &[String]) -> &[String] {
    let Some(first) = tokens.first().map(|token| command_basename(token)) else {
        return tokens;
    };
    if matches!(
        first,
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" | "cmd" | "cmd.exe"
    ) && let Some(position) = tokens
        .iter()
        .position(|token| matches!(token.as_str(), "-command" | "-c" | "/c"))
    {
        return &tokens[position.saturating_add(1)..];
    }
    if matches!(first, "bash" | "zsh" | "sh")
        && let Some(position) = tokens
            .iter()
            .position(|token| matches!(token.as_str(), "-c" | "-lc"))
    {
        return &tokens[position.saturating_add(1)..];
    }
    tokens
}

fn contains_shell_syntax(command: &[String]) -> bool {
    command
        .iter()
        .any(|token| token.contains([';', '&', '|', '>', '<', '`', '$', '\n', '\r']))
}

pub fn script_is_read_only(script: &str) -> bool {
    let bash = ["bash".to_string(), "-lc".to_string(), script.to_string()];
    if command_mutation(&bash, None) == CommandMutation::ReadOnly {
        return true;
    }
    let powershell = [
        "pwsh".to_string(),
        "-NoProfile".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ];
    command_mutation(&powershell, None) == CommandMutation::ReadOnly
}

pub fn command_mutation(command: &[String], cwd: Option<&Path>) -> CommandMutation {
    if command_workspace_access(command) == CommandWorkspaceAccess::ReadOnly {
        return CommandMutation::ReadOnly;
    }
    let paths = mutating_command_paths(command, cwd);
    if paths.is_some() || is_known_mutating_command(command) {
        CommandMutation::KnownMutation { paths }
    } else {
        CommandMutation::Uncertain
    }
}

fn is_known_mutating_command(command: &[String]) -> bool {
    if let Some((_, script)) = codex_shell_command::bash::extract_bash_command(command) {
        if let Some(commands) = codex_shell_command::bash::parse_shell_script_into_commands(script) {
            return commands.iter().any(|argv| is_known_mutating_argv(argv));
        }
        return codex_shell_command::bash::possible_command_argvs(script)
            .iter()
            .any(|argv| is_known_mutating_argv(argv))
            || has_shell_output_redirect(script, RedirectSyntax::Posix);
    }
    if let Some((_, script)) =
        codex_shell_command::powershell::extract_powershell_command(command)
    {
        if let Some(commands) =
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(command)
        {
            return commands.iter().any(|argv| is_known_mutating_argv(argv));
        }
        return opaque_shell_has_mutation_intent(script, RedirectSyntax::PowerShell);
    }
    if command
        .first()
        .is_some_and(|program| command_basename(&program.to_ascii_lowercase()) == "cmd")
    {
        if let Some(argv) = simple_wrapped_script_argv(command) {
            return is_known_mutating_argv(&argv);
        }
        if let Some(position) = command.iter().position(|arg| arg.eq_ignore_ascii_case("/c"))
            && let [script] = &command[position + 1..]
        {
            return opaque_shell_has_mutation_intent(script, RedirectSyntax::Cmd);
        }
        return false;
    }
    is_known_mutating_argv(command)
}

fn is_known_mutating_argv(command: &[String]) -> bool {
    let command = crate::command_preflight::formatter::rustup_child(command).unwrap_or(command);
    if crate::managed_cargo_lane::requests_source_changes(command) {
        return true;
    }
    // Structured argv already separates command position from argument data.
    let normalized = command
        .iter()
        .map(|part| part.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let unwrapped = normalized.as_slice();
    if (is_format_only_tokens(unwrapped) && !unwrapped.iter().any(|token| token == "--check"))
        || matches!(
            unwrapped,
            [first, second, ..]
                if first == "just"
                    && matches!(second.as_str(), "fix" | "fix-lane" | "fix-workspace" | "fmt")
        )
    {
        return true;
    }
    if matches!(
        git_subcommand(unwrapped),
        Some(
            "add"
                | "apply"
                | "checkout"
                | "clean"
                | "commit"
                | "merge"
                | "mv"
                | "rebase"
                | "reset"
                | "restore"
                | "rm"
                | "switch"
        )
    ) {
        return true;
    }
    unwrapped
        .first()
        .is_some_and(|program| is_known_mutating_program(program))
}

fn opaque_shell_has_mutation_intent(script: &str, syntax: RedirectSyntax) -> bool {
    // Keep a literal leading command or a shell output redirect, without
    // treating an arbitrary word inside opaque source as an executable.
    script
        .split_whitespace()
        .next()
        .is_some_and(|program| is_known_mutating_program(&program.to_ascii_lowercase()))
        || has_shell_output_redirect(script, syntax)
}

fn is_known_mutating_program(program: &str) -> bool {
    matches!(
        command_basename(program),
        "add-content"
            | "chmod"
            | "chown"
            | "chgrp"
            | "copy-item"
            | "cp"
            | "dd"
            | "del"
            | "erase"
            | "md"
            | "mkdir"
            | "move-item"
            | "mv"
            | "new-item"
            | "ni"
            | "out-file"
            | "patch"
            | "rd"
            | "reg"
            | "remove-item"
            | "ren"
            | "rename-item"
            | "rm"
            | "rmdir"
            | "rsync"
            | "set-content"
            | "set-item"
            | "set-itemproperty"
            | "tee"
            | "tee-object"
            | "touch"
            | "truncate"
    )
}

fn mutating_command_paths(command: &[String], cwd: Option<&Path>) -> Option<BTreeSet<PathBuf>> {
    // Windows exec wraps every command as `pwsh -Command <script>`; without
    // unwrapping, no wrapped mutator could ever report exact paths.
    if let Some(script_argv) = simple_wrapped_script_argv(command) {
        return mutating_command_paths(&script_argv, cwd);
    }
    let program = command.first()?.to_ascii_lowercase();
    let program = command_basename(&program);
    let args = &command[1..];
    if args.iter().any(|arg| {
        arg.contains(['*', '?', '|', '>', '<', ';', '&', '$', '`']) || arg.starts_with('@')
    }) {
        return None;
    }

    let operands = match program {
        "touch" | "truncate" | "mkdir" | "md" | "rmdir" | "rd" | "rm" | "del" | "erase" => {
            simple_path_operands(args)?
        }
        "cp" | "mv" => {
            let paths = simple_path_operands(args)?;
            (paths.len() >= 2).then_some(paths)?
        }
        "chmod" | "chown" | "chgrp" => {
            let operands = simple_path_operands(args)?;
            (operands.len() >= 2).then(|| operands.into_iter().skip(1).collect())?
        }
        // rustfmt can recursively rewrite out-of-line modules, including ones
        // discovered through configuration. Its argv is not an exact write set.
        "rustfmt" => return None,
        "prettier" if !args.iter().any(|arg| arg == "--check") => simple_path_operands(args)?,
        _ => return None,
    };
    let paths = operands
        .into_iter()
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                Some(path)
            } else {
                cwd.map(|cwd| cwd.join(path))
            }
        })
        .collect::<Option<BTreeSet<_>>>()?;
    (!paths.is_empty()).then_some(paths)
}

/// Additional spellings for rechecking already-observed files, not a write set
/// or authority to open an operand. Keep structured argv boundaries intact.
pub fn wrapped_source_hints(command: &[String]) -> Vec<String> {
    if let Some((_, script)) = codex_shell_command::powershell::extract_powershell_command(command) {
        if let Some(commands) =
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(command)
        {
            return commands.into_iter().flatten().collect();
        }
        return shell_filter_tokens(script);
    }
    simple_wrapped_script_argv(command).unwrap_or_default()
}

/// The argv of a shell wrapper whose single script is one plain command: no
/// quoting, expansion, wildcard, list, redirect or comment syntax, so splitting
/// on whitespace yields exactly the words the shell passes to the program.
fn simple_wrapped_script_argv(command: &[String]) -> Option<Vec<String>> {
    let program = command.first()?.to_ascii_lowercase();
    let (script_flags, posix): (&[&str], bool) = match command_basename(&program) {
        "pwsh" | "powershell" => (&["-command", "-c"], false),
        "cmd" => (&["/c"], false),
        "bash" | "sh" | "zsh" => (&["-c", "-lc"], true),
        _ => return None,
    };
    let position = command
        .iter()
        .position(|arg| script_flags.contains(&arg.to_ascii_lowercase().as_str()))?;
    let [script] = &command[position.saturating_add(1)..] else {
        return None;
    };
    if command_basename(&program) == "cmd"
        && (position != 2 || !command[1].eq_ignore_ascii_case("/d"))
    {
        return None;
    }
    if script.contains([
        '\'', '"', '`', '$', '*', '?', '[', ']', '{', '}', '(', ')', '|', '&', ';', '<', '>', '@',
        '#', ',', '%', '~', '!', '^', '\n', '\r',
    ]) || (posix && script.contains('\\'))
    {
        return None;
    }
    let argv = script
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    // A nested wrapper is not one plain command.
    (!argv.is_empty() && simple_wrapped_script_argv(&argv).is_none()).then_some(argv)
}

fn simple_path_operands(args: &[String]) -> Option<Vec<String>> {
    let mut operands = Vec::new();
    let mut options_ended = false;
    for arg in args {
        if !options_ended && arg == "--" {
            options_ended = true;
        } else if !options_ended && arg.starts_with('-') {
            if !matches!(
                arg.as_str(),
                "-f" | "--force"
                    | "-r"
                    | "-R"
                    | "--recursive"
                    | "-p"
                    | "--parents"
                    | "-v"
                    | "--verbose"
            ) {
                return None;
            }
        } else {
            operands.push(arg.clone());
        }
    }
    Some(operands)
}

fn normalized_command_tokens(command: &[String]) -> Vec<String> {
    // Structured argv already owns its boundaries. Split only a proven plain
    // shell script, never filenames such as `a --check b.rs`.
    let script = simple_wrapped_script_argv(command);
    script
        .as_deref()
        .unwrap_or(command)
        .iter()
        .map(|part| part.to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

fn command_basename(token: &str) -> &str {
    let basename = token.rsplit(['/', '\\']).next().unwrap_or(token);
    basename.strip_suffix(".exe").unwrap_or(basename)
}
