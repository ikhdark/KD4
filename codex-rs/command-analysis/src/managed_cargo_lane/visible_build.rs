//! Owns the conservative text scan for a hidden Cargo build.

use codex_shell_command::validation::is_execution_wrapper;

use crate::command_syntax::CommandSyntax;
use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::extract_cmd_command;
use crate::command_syntax::possible_cmd_commands;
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

/// Possible-build recognition for a shell envelope whose effective state is not
/// proved, in that shell's own dialect. CMD owns the complete tail after /c or
/// /k, not each launch argument separately; Cargo's program and subcommand can
/// span those arguments. POSIX source uses its AST owner, which sees through
/// prefix assignments and command substitutions; the established word scan
/// still applies, so source the AST cannot recover keeps its rejection.
pub(super) fn shell_visibly_builds(command: &[String], shell: CommandSyntax, depth: usize) -> bool {
    let args = command.get(1..).unwrap_or(&[]);
    match shell {
        CommandSyntax::Cmd => extract_cmd_command(command).map_or_else(
            || args.iter().any(|script| visibly_builds_cmd(script, depth)),
            |script| visibly_builds_cmd(script.as_ref(), depth),
        ),
        CommandSyntax::Posix => {
            let builds = |script: &str| {
                codex_shell_command::bash::possible_command_argvs(script)
                    .iter()
                    .any(|argv| visibly_builds_argv(argv, depth))
                    || visibly_builds_at_depth(script, depth)
            };
            codex_shell_command::bash::extract_bash_command(command).map_or_else(
                || args.iter().any(|script| builds(script)),
                |(_, script)| builds(script),
            )
        }
        CommandSyntax::PowerShell => args
            .iter()
            .any(|script| visibly_builds_at_depth(script, depth)),
    }
}

fn visibly_builds_cmd(script: &str, depth: usize) -> bool {
    fn possible(argv: &[String], depth: usize) -> bool {
        if visibly_builds_argv(argv, depth) { return true; }
        let Some((program, args)) = argv.split_first() else { return false };
        codex_shell_command::cmd_lexer::conditional_body(program, args)
            .is_some_and(|body| possible(body, depth + 1))
    }
    possible_cmd_commands(script).is_none_or(|commands| {
        commands.iter().any(|argv| possible(argv, depth))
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
        return shell_visibly_builds(argv, shell, depth + 1);
    }
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let binary = program_name(program).to_ascii_lowercase();
    if is_execution_wrapper(&binary) {
        use codex_shell_command::validation::ExecutionWrapper;
        use codex_shell_command::validation::decode_execution_wrapper;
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
