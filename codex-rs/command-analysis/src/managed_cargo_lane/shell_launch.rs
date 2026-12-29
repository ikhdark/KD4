//! Owns admission of Cargo hidden inside a shell launch.

use crate::command_syntax::CommandSyntax;
use crate::command_syntax::argv_commands;

use super::AdmissionConfig;
use super::Launch;
use super::Obstacle;
use super::check;
use super::reach;
use super::refusal::Occupied;
use super::visible_build::possible_commands;
use super::visible_build::visibly_builds_argv;

const LINE_HIDES_DIRECTORY: &str =
    "This shell line does not show which directory Cargo would build into.";

/// `command` is the whole shell launch and `args` are the shell's arguments.
pub(super) fn check_shell_launch(
    command: &[String],
    args: &[String],
    shell: CommandSyntax,
    launch: Launch<'_>,
    config: &mut AdmissionConfig,
) -> Result<(), Obstacle> {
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
            return Err("PowerShell EncodedCommand has several arguments.".to_owned().into());
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "Cannot decode PowerShell EncodedCommand.".to_owned())?;
        const INVALID_UTF16: &str = "PowerShell EncodedCommand is not UTF-16LE.";
        if bytes.len() % 2 != 0 {
            return Err(INVALID_UTF16.to_owned().into());
        }
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        let script = String::from_utf16(&units).map_err(|_| INVALID_UTF16.to_owned())?;
        let mut decoded = command[..index + 1].to_vec();
        decoded.extend(["-Command".into(), script]);
        return Ok(check(&decoded, launch.inner(), config)?);
    }
    // A standalone literal command proves its folder and its environment.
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
                codex_shell_command::launch::standalone_argv(script)
            })
        }
        CommandSyntax::Cmd => None,
    };
    if let Some(argv) = standalone {
        return Ok(check(&argv, launch.inner(), config)?);
    }
    // The commands of a literal line, or else what can be seen of them.
    let stages = argv_commands(command, Some(shell))
        .or_else(|| possible_commands(command, shell))
        .ok_or_else(|| LINE_HIDES_DIRECTORY.to_owned())?;
    for stage in &stages {
        check(stage, launch.inner(), config)?;
    }
    // An earlier command can move a later one to another folder or environment. What it
    // would change to then stands in the line.
    if stages.iter().any(|stage| visibly_builds_argv(stage, 0))
        && let Some(managed) = reach::named(command, launch)
    {
        return Err(Occupied::possible(LINE_HIDES_DIRECTORY, managed, launch.cwd).into());
    }
    Ok(())
}
