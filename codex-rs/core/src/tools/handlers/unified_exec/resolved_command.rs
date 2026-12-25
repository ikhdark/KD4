//! Owns turning a decoded command into the argv that is launched.

use crate::shell::Shell;
use crate::shell::resolve_use_login_shell;
use super::arguments::ExecCommandArgs;

#[derive(Debug)]
pub(crate) struct ResolvedCommand {
    pub(crate) command: Vec<String>,
    pub(crate) safety_command: Vec<String>,
    pub(crate) use_login_shell: bool,
}

pub(crate) fn get_command(
    args: &ExecCommandArgs,
    environment_shell: Option<&Shell>,
    allow_login_shell: bool,
) -> Result<ResolvedCommand, String> {
    let use_login_shell = resolve_use_login_shell(args.login, allow_login_shell)?;
    let invocation = args.command_invocation();

    if let Some(command) = invocation.direct_argv() {
        return Ok(ResolvedCommand {
            safety_command: command.clone(),
            command,
            use_login_shell,
        });
    }

    let shell = environment_shell
        .ok_or_else(|| "script command requires a resolved PowerShell 7 executable".to_string())?;
    let command = invocation
        .to_exec_args(shell, use_login_shell)
        .map_err(|error| error.to_string())?;
    // Encoded script_body launches carry clear source separately for policy.
    let safety_command = if invocation.is_powershell_script() {
        invocation
            .to_safety_args(shell, use_login_shell)
            .map_err(|error| error.to_string())?
    } else {
        command.clone()
    };
    Ok(ResolvedCommand {
        safety_command,
        command,
        use_login_shell,
    })
}
