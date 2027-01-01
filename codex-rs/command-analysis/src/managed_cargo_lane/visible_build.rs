//! Owns the conservative text scan for a hidden Cargo build.

use codex_shell_command::cmd_lexer;
use codex_shell_command::launch::ExecutionWrapper;
use codex_shell_command::launch::decode_execution_wrapper;
use codex_shell_command::launch::is_execution_wrapper;

use crate::command_syntax::CommandSyntax;
use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::possible_powershell_commands;
use crate::command_syntax::program_name;
use super::cargo_command::cargo_builtin;
use super::cargo_command::cargo_subcommand;
use super::cargo_command::is_cargo_program;
use super::cargo_command::raw_build;

fn potential_build(argv: &[String]) -> bool {
    // Opaque shell commands cannot assume a plugin/help invocation is read-only
    // until configured aliases have been expanded in a known environment.
    raw_build(argv)
        || argv
            .first()
            .is_some_and(|program| is_cargo_program(program))
            && cargo_subcommand(&argv[1..]).is_some_and(|(_, name)| !cargo_builtin(name))
}

/// What can be seen of the commands in a shell line whose effective state is not proved, in
/// that shell's own dialect. `None` if the line cannot be split at all. CMD owns the complete
/// tail after its script switch, not each launch argument separately; Cargo's program and subcommand
/// can span those arguments. The AST of a POSIX script sees through prefix assignments and command
/// substitutions, and the word scan covers what it cannot recover.
pub(super) fn possible_commands(command: &[String], shell: CommandSyntax) -> Option<Vec<Vec<String>>> {
    let args = command.get(1..).unwrap_or(&[]);
    Some(match shell {
        CommandSyntax::Cmd => match cmd_lexer::inline_script(args) {
            Some(script) => cmd_lexer::possible_commands(&script)?,
            None => args.iter().map(|script| cmd_lexer::possible_commands(script)).collect::<Option<Vec<_>>>()?.concat(),
        },
        CommandSyntax::Posix => {
            let commands = |script: &str| {
                let mut commands = codex_shell_command::bash::possible_command_argvs(script);
                commands.extend(possible_powershell_commands(script));
                commands
            };
            match codex_shell_command::bash::extract_bash_command(command) {
                Some((_, script)) => commands(script),
                None => args.iter().flat_map(|script| commands(script)).collect(),
            }
        }
        CommandSyntax::PowerShell => args.iter().flat_map(|script| possible_powershell_commands(script)).collect(),
    })
}

pub(super) fn visibly_builds(script: &str) -> bool {
    visibly_builds_at_depth(script, 0)
}

fn visibly_builds_at_depth(script: &str, depth: usize) -> bool {
    if depth > 4 {
        return true;
    }
    possible_powershell_commands(script)
        .iter()
        .any(|argv| visibly_builds_argv(argv, depth))
}

pub(super) fn visibly_builds_argv(argv: &[String], depth: usize) -> bool {
    if depth > 4 {
        return true;
    }
    if potential_build(argv) {
        return true;
    }
    // A nested shell hides its own assignments and cd from the outer
    // flattening, so a build inside it is as visible as one outside it.
    if let Some(shell) = direct_shell_syntax(argv) {
        return possible_commands(argv, shell)
            .is_none_or(|commands| commands.iter().any(|argv| visibly_builds_argv(argv, depth + 1)));
    }
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let binary = program_name(program).to_ascii_lowercase();
    if is_execution_wrapper(&binary) {
        return match decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => visibly_builds_argv(&args[index..], depth + 1),
            ExecutionWrapper::NonExecution | ExecutionWrapper::Opaque => false,
        };
    }
    if binary == "call" {
        return visibly_builds_argv(
            args.strip_prefix(&["--".to_string()]).unwrap_or(args),
            depth + 1,
        );
    }
    matches!(binary.as_str(), "iex" | "invoke-expression")
        && args
            .iter()
            .any(|source| visibly_builds_at_depth(source, depth + 1))
}
