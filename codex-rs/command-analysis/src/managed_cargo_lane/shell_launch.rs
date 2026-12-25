//! Owns admission of Cargo hidden inside a shell launch.

use crate::command_syntax::CommandSyntax;
use crate::command_syntax::argv_commands;

use super::AdmissionConfig;
use super::Launch;
use super::check;
use super::rejection::rejected;
use super::rejection::rejected_build;
use super::visible_build::shell_visibly_builds;
use super::visible_build::visibly_builds_argv;

const SHELL_STATE_UNRESOLVED: &str =
    "Cannot resolve Cargo's effective shell state; use standalone literal argv.";

/// `command` is the whole shell launch and `args` are the shell's arguments.
pub(super) fn check_shell_launch(
    command: &[String],
    args: &[String],
    shell: CommandSyntax,
    launch: Launch<'_>,
    config: &mut AdmissionConfig,
) -> Result<(), String> {
    if shell == CommandSyntax::PowerShell
        && let Some(index) = args
            .iter()
            .take_while(|arg| {
                !matches!(arg.to_ascii_lowercase().as_str(), "-command" | "-c" | "-file" | "-f")
            })
            .position(|arg| {
                matches!(arg.to_ascii_lowercase().as_str(), "-encodedcommand" | "-enc" | "-ec" | "-e")
            })
    {
        use base64::Engine as _;
        let [encoded] = &args[index + 1..] else {
            return Err(rejected("Cannot resolve PowerShell EncodedCommand arguments."));
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| rejected("Cannot decode PowerShell EncodedCommand."))?;
        const INVALID_UTF16: &str = "PowerShell EncodedCommand is not UTF-16LE.";
        if bytes.len() % 2 != 0 {
            return Err(rejected(INVALID_UTF16));
        }
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        let script = String::from_utf16(&units).map_err(|_| rejected(INVALID_UTF16))?;
        let mut decoded = command[..index + 1].to_vec();
        decoded.extend(["-Command".into(), script]);
        return check(&decoded, launch.inner(), config);
    }
    let parsed = std::cell::OnceCell::new();
    let parsed = || parsed.get_or_init(|| argv_commands(command, Some(shell)));
    // A flattened command list cannot model assignments, cd, functions or
    // expansion. Only a standalone literal command proves its environment.
    let standalone = match shell {
        CommandSyntax::PowerShell => codex_shell_command::powershell::extract_powershell_command(
            command,
        )
        .and_then(|(_, script)| {
            codex_shell_command::powershell::standalone_powershell_inspection_argv(script)
        }),
        // Only the exact `shell -c script` shape names the script. A later
        // positional parameter is $0/$1 data, not the command that runs.
        CommandSyntax::Posix => {
            codex_shell_command::bash::extract_bash_command(command).and_then(|(_, script)| {
                codex_shell_command::validation::standalone_argv(script)
            })
        }
        CommandSyntax::Cmd => parsed()
            .as_ref()
            .filter(|stages| stages.len() == 1)
            .and_then(|stages| stages.first().cloned())
            .filter(|stage| !stage.iter().any(|arg| arg.contains(['%', '!']))),
    };
    if let Some(argv) = standalone {
        return check(&argv, launch.inner(), config);
    }
    // Flattening cannot prove the effective cwd/environment of a build.
    // A failed precise lowering must not turn a visible build into admission.
    if shell_visibly_builds(command, shell, 0)
        || parsed().as_ref().is_some_and(|stages| {
            stages.iter().any(|stage| visibly_builds_argv(stage, 0))
        })
    {
        return Err(rejected_build(
            SHELL_STATE_UNRESOLVED,
            launch.cwd,
            launch.allow_native_filesystem_reads,
        ));
    }
    // Read-only commands remain admissible.
    if let Some(stages) = parsed() {
        for stage in stages {
            check(stage, launch.inner(), config)?;
        }
    }
    Ok(())
}
