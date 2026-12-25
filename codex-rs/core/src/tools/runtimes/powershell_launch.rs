//! Owns the PowerShell form of a command that is about to launch.

use std::collections::HashMap;
use std::path::Path;

use codex_shell_command::powershell::ProvenPowershellDirectArgv;
use codex_shell_command::powershell::extract_powershell_command;
use codex_shell_command::powershell::prefix_powershell_script_with_utf8;
use codex_shell_command::powershell::preserve_powershell_native_exit_code;
use codex_shell_command::powershell::prove_noprofile_powershell_command_as_direct_argv;

pub(crate) async fn prove_noprofile_powershell_direct_argv_async(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<ProvenPowershellDirectArgv> {
    let command = command.to_vec();
    let cwd = cwd.to_path_buf();
    let env = env.clone();
    crate::tools::run_blocking_command_analysis(move || {
        prove_noprofile_powershell_command_as_direct_argv(&command, &cwd, &env)
    })
    .await
    .ok()
    .flatten()
}

pub(crate) struct ShellCommandPreparation<'a> {
    pub(crate) command: &'a [String],
    pub(crate) command_for_approval: &'a [String],
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) approved_powershell_direct_argv: Option<&'a Vec<String>>,
    pub(crate) proof_cwd: Option<&'a Path>,
}

/// Prepares the shared PowerShell handoff used by direct shell and unified exec launches.
pub(crate) async fn prepare_shell_command(input: ShellCommandPreparation<'_>) -> Vec<String> {
    let command = input.command;
    if extract_powershell_command(command).is_none() {
        return command.to_vec();
    }

    let proof_command = input.command_for_approval;
    let approved_direct_command = if let (Some(approved), Some(cwd)) =
        (input.approved_powershell_direct_argv, input.proof_cwd)
    {
        prove_noprofile_powershell_direct_argv_async(proof_command, cwd, input.env)
            .await
            .and_then(|proof| proof.into_command_for_state(proof_command, cwd, input.env))
            .is_some_and(|direct| &direct == approved)
    } else {
        false
    };
    if approved_direct_command {
        return command.to_vec();
    }
    let command = prefix_powershell_script_with_utf8(command);
    // Preserve native status when either inspectable source matches the
    // script suffix prepared for launch.
    [input.command_for_approval, input.command]
        .into_iter()
        .filter_map(|candidate| extract_powershell_command(candidate).map(|(_, script)| script))
        .find_map(|script| preserve_powershell_native_exit_code(&command, script))
        .unwrap_or(command)
}
