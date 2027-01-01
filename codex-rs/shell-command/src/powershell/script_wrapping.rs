//! Owns the preamble with the exit-code suffix added to a script.

use super::extract_powershell_command_details;
use super::is_plain_powershell_command_line;
use super::powershell_script_commands;
use crate::script_commands::LastPipeline;

/// Prefixed command for powershell shell calls to request UTF-8 console output.
pub const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";

pub(super) fn has_powershell_preamble(trimmed: &str) -> bool {
    // Using/parameter/advanced-script preambles have placement rules. When
    // comments, attributes or a BOM hide the insertion point, leave the source
    // intact rather than adding a statement or introducing a new scope.
    let first_word = trimmed
        .split(|ch: char| !ch.is_alphanumeric())
        .next()
        .unwrap_or_default();
    trimmed.starts_with(['#', '[', '\u{feff}'])
        || trimmed.starts_with("<#")
        || [
            "using",
            "param",
            "dynamicparam",
            "begin",
            "process",
            "end",
            "clean",
        ]
        .iter()
        .any(|word| first_word.eq_ignore_ascii_case(word))
}

/// Do not place an executable statement before a position-sensitive script header.
pub fn script_with_utf8_output(script: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = script.trim_start();
    if has_powershell_preamble(trimmed) || trimmed.starts_with(UTF8_OUTPUT_PREFIX) {
        script.into()
    } else {
        format!("{UTF8_OUTPUT_PREFIX}{script}").into()
    }
}

pub fn prefix_powershell_script_with_utf8(command: &[String]) -> Vec<String> {
    let Some(extracted) = extract_powershell_command_details(command) else {
        return command.to_vec();
    };

    match script_with_utf8_output(extracted.script) {
        std::borrow::Cow::Borrowed(_) => command.to_vec(),
        std::borrow::Cow::Owned(script) => extracted.with_script(command, &script),
    }
}

/// Clears a stale native exit code before the command runs.
pub const NATIVE_EXIT_CODE_PROLOGUE: &str = "$global:LASTEXITCODE = $null\n";

/// Reports the command's own native exit code. A command that failed without
/// one (not found, cmdlet error) still exits 1, and success still exits 0.
pub const NATIVE_EXIT_CODE_EPILOGUE: &str = "\n$codexCommandSucceeded = $?; $codexNativeExitCode = $global:LASTEXITCODE\nif (-not $codexCommandSucceeded) { if ($codexNativeExitCode -is [int] -and $codexNativeExitCode -ne 0) { exit $codexNativeExitCode }; exit 1 }";

/// `pwsh -Command` reports every failing native exit code as 1. Keep the code of
/// the script's last command. A position-sensitive header is left as written.
pub fn script_with_native_exit_code(script: &str) -> std::borrow::Cow<'_, str> {
    if has_powershell_preamble(script.trim_start()) {
        script.into()
    } else {
        format!("{NATIVE_EXIT_CODE_PROLOGUE}{script}{NATIVE_EXIT_CODE_EPILOGUE}").into()
    }
}

/// Whether the exit-code suffix can be added to this script and is read on its own.
fn reports_native_exit_code(script: &str) -> bool {
    !has_powershell_preamble(script.trim_start()) && !script.ends_with('`')
}

/// The last pipeline of an inline script, when nothing else can decide the exit code of the
/// launch and [`report_powershell_native_exit_code`] applies to it.
pub fn exit_deciding_powershell_pipeline(command: &[String]) -> Option<LastPipeline> {
    let extracted = extract_powershell_command_details(command)?;
    if !reports_native_exit_code(extracted.script) {
        return None;
    }
    let script = powershell_script_commands(extracted.shell, extracted.script)?;
    (!script.last_pipeline.commands.is_empty()).then_some(script.last_pipeline)
}

/// A reduced exit code hides codes such as a validation runner's 75 ("busy,
/// pending"). When the original script is one plain command line ending the
/// spawned script, keep that command's exit code.
/// Apply only at launch, after approval and classification saw the original script.
/// Returns `None` when the script does not qualify or does not end `command`.
pub fn preserve_powershell_native_exit_code(
    command: &[String],
    original_script: &str,
) -> Option<Vec<String>> {
    if !is_plain_powershell_command_line(original_script) {
        return None;
    }
    report_powershell_native_exit_code(command, original_script)
}

/// The same for a script whose last pipeline is known to decide its exit code. Returns `None`
/// when the script does not end `command` or cannot take the suffix.
pub fn report_powershell_native_exit_code(
    command: &[String],
    original_script: &str,
) -> Option<Vec<String>> {
    if !reports_native_exit_code(original_script) {
        return None;
    }
    let extracted = extract_powershell_command_details(command)?;
    let preamble = extracted.script.strip_suffix(original_script)?;
    let script = format!("{preamble}{}", script_with_native_exit_code(original_script));
    Some(extracted.with_script(command, &script))
}
