//! Owns refusing inspection commands whose Windows command line would be too long.

#[cfg(windows)]
pub(crate) fn windows_argument_units(arg: &str) -> usize {
    // std::process protects literal quotes and quotes empty/space/tab args.
    let quoted = arg.is_empty() || arg.contains([' ', '\t']);
    let mut units = 1 + 2 * usize::from(quoted); // separator and surrounding quotes
    let mut backslashes = 0;
    for unit in arg.encode_utf16() {
        units += 1;
        match unit {
            92 => backslashes += 1, // '\\'
            34 => {
                units += backslashes + 1;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    units + usize::from(quoted) * backslashes
}

#[cfg(windows)]
const COMMAND_LINE_TOO_LONG: &str = "Git paths exceed Windows' command-line limit; request a smaller literal path set (splitting can change rename or history selection)";

#[cfg(windows)]
pub(crate) fn check_inspection_argv(args: &[&str]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    let launcher_units = crate::git_executable().as_os_str().encode_wide().count() + 3;
    // Include the hardened read owner's fixed config flags. The working
    // directory and private-index/config values are not in the command line.
    let hooks = format!("core.hooksPath={}", crate::DISABLED_HOOKS_PATH);
    let fixed = ["-c", "core.fsmonitor=false", "-c", hooks.as_str()];
    let units = fixed.iter().chain(args).fold(launcher_units, |total, arg| {
        total.saturating_add(windows_argument_units(arg))
    });
    if units > 32_767 {
        return Err(COMMAND_LINE_TOO_LONG.into());
    }
    Ok(())
}
