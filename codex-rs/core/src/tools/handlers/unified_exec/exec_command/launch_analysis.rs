//! Owns the read-only analyses that classify a command before anything is launched.

use std::path::Path;

use codex_command_analysis::command_shape::CommandInvocation;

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
