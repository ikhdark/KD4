//! Owns when arguments to cmd.exe must be passed raw instead of quoted.

/// Adds Windows process arguments without applying MSVCRT escaping to a
/// `cmd.exe /c` or `cmd.exe /k` script. CMD uses its own quoting rules, so
/// a single final script argument is appended as one raw, outer-quoted tail.
#[cfg(windows)]
pub fn configure_windows_command_args<S>(
    command: &mut std::process::Command,
    program: &std::ffi::OsStr,
    args: &[S],
) where
    S: AsRef<std::ffi::OsStr>,
{
    use std::os::windows::process::CommandExt;

    let Some(payload_index) = windows_cmd_payload_index(program, args) else {
        command.args(args.iter().map(AsRef::as_ref));
        return;
    };

    command.args(args[..payload_index].iter().map(AsRef::as_ref));
    let mut payload = std::ffi::OsString::from("\"");
    payload.push(args[payload_index].as_ref());
    payload.push("\"");
    command.raw_arg(payload);
}

/// Returns the script index for a standalone CMD command switch followed by
/// exactly one final argument. Other shapes use normal argument handling; a
/// later switch-shaped script token cannot start another command boundary.
#[cfg(windows)]
pub fn windows_cmd_payload_index<S>(program: &std::ffi::OsStr, args: &[S]) -> Option<usize>
where
    S: AsRef<std::ffi::OsStr>,
{
    let executable = std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy();
    if !executable.eq_ignore_ascii_case("cmd") && !executable.eq_ignore_ascii_case("cmd.exe") {
        return None;
    }

    let command_switch = args.iter().position(|arg| {
        let arg = arg.as_ref();
        arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k")
    })?;
    let payload_index = command_switch + 1;
    (payload_index + 1 == args.len()).then_some(payload_index)
}
