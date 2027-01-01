//! Owns the analysis of a launch: the commands it starts, and why it may not start.

use std::path::Path;

use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::argv_contents;
use codex_shell_command::launch::powershell_contents;

use crate::command_shape::CommandInvocation;
pub use crate::managed_cargo_lane::CARGO_BUILD_JOBS;
pub use crate::managed_cargo_lane::CargoBuild;
pub use crate::managed_cargo_lane::cargo_build;
use crate::test_creation::TEST_CREATION_REFUSAL;
use crate::test_creation::command_creates_tests;

mod inputs;
mod runners;

pub use inputs::LaunchInputs;
pub use inputs::cargo_packages;
pub use inputs::launch_inputs;
pub use runners::repository_runners;

/// Reading a script needs its parser, so this runs on the analysis worker. The repository of
/// `cwd` may declare commands of its own.
pub async fn launch_contents(
    invocation: &CommandInvocation,
    cwd: &Path,
) -> Result<LaunchContents, tokio::task::JoinError> {
    let invocation = invocation.clone();
    let cwd = cwd.to_path_buf();
    crate::run_blocking_command_analysis(move || {
        let load_runners = || repository_runners(&cwd);
        match &invocation {
            CommandInvocation::Argv { program, args } => {
                let command = std::iter::once(program).chain(args).cloned().collect::<Vec<_>>();
                argv_contents(&command, &load_runners)
            }
            CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
                powershell_contents(script, &load_runners)
            }
        }
    })
    .await
}

/// Saving new tests in the user's project is the only work that is refused here. The caller
/// still asks for the permissions of the others.
pub async fn refusal(
    contents: &LaunchContents,
    cwd: &Path,
    workspace: &Path,
) -> Option<&'static str> {
    if contents.test_writes.is_empty() {
        return None;
    }
    let creates = command_creates_tests(&contents.test_writes, cwd, workspace).await;
    creates.then_some(TEST_CREATION_REFUSAL)
}

/// The same for a process that is launched by its argv.
pub async fn launch_refusal(
    command: &[String],
    cwd: &Path,
) -> Result<Option<&'static str>, tokio::task::JoinError> {
    let Some((program, args)) = command.split_first() else { return Ok(None) };
    let invocation = CommandInvocation::Argv { program: program.clone(), args: args.to_vec() };
    let contents = launch_contents(&invocation, cwd).await?;
    Ok(refusal(&contents, cwd, cwd).await)
}
