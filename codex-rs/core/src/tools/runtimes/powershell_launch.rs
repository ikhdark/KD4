//! Owns the PowerShell form of a command that is about to launch.

use std::collections::HashMap;
use std::path::Path;

use codex_shell_command::powershell::ProvenPowershellDirectArgv;
use codex_shell_command::powershell::extract_powershell_command;
use codex_shell_command::powershell::prefix_powershell_script_with_utf8;
use codex_shell_command::powershell::preserve_powershell_native_exit_code;
use codex_shell_command::powershell::prove_noprofile_powershell_command_as_direct_argv;
use codex_shell_command::powershell::report_powershell_native_exit_code;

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
    pub(crate) proof_cwd: &'a Path,
    /// `pwsh` reports every failure as 1. A search that could not read a path must not look like one
    /// that found nothing, so such a script keeps the code of its last native command.
    pub(crate) ends_with_search: bool,
}

/// Prepares the shared PowerShell handoff used by direct shell and unified exec launches.
pub(crate) async fn prepare_shell_command(input: ShellCommandPreparation<'_>) -> Vec<String> {
    let proof_command = input.command_for_approval;
    // Only re-encode the exact owned script_body envelope. Opaque commands
    // never become policy input and are never decoded as arbitrary source.
    let encoded = extract_powershell_command(input.command).is_none();
    let command = if encoded { proof_command } else { input.command };
    let approved_direct_command = if let Some(approved) = input.approved_powershell_direct_argv {
        let cwd = input.proof_cwd;
        prove_noprofile_powershell_direct_argv_async(proof_command, cwd, input.env)
            .await
            .and_then(|proof| proof.into_command_for_state(proof_command, cwd, input.env))
            .is_some_and(|direct| &direct == approved)
    } else {
        false
    };
    // Proof can also certify a literal the conservative syntax guard
    // would reject (e.g. a double-quoted argument without substitutions).
    // Never transfer that proof to a different script or shell.
    let wrapped = if approved_direct_command && command == proof_command
        && let [.., flag, script] = command
        && flag == "-Command"
    {
        let mut launch = command.to_vec();
        let source = codex_shell_command::powershell::script_with_native_exit_code(script);
        launch[command.len() - 1] = source.into_owned();
        if encoded {
            prefix_powershell_script_with_utf8(&launch)
        } else {
            launch
        }
    } else {
        let prepared = prefix_powershell_script_with_utf8(command);
        [proof_command, command]
            .into_iter()
            .filter_map(|candidate| extract_powershell_command(candidate).map(|(_, script)| script))
            .find_map(|script| if input.ends_with_search {
                report_powershell_native_exit_code(&prepared, script)
            } else {
                preserve_powershell_native_exit_code(&prepared, script)
            })
            .unwrap_or(prepared)
    };
    if encoded {
        codex_command_analysis::command_shape::reencode_powershell_launch(
            input.command, proof_command, &wrapped,
        ).unwrap_or_else(|| input.command.to_vec())
    } else {
        wrapped
    }
}
