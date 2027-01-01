//! Extracting the script of a PowerShell launch.

mod native_executable;
mod script_wrapping;

use std::collections::HashMap;

use std::path::Path;
use std::path::PathBuf;

pub use crate::command_safety::PowershellDirectArgvCandidate;

use crate::command_safety::PowershellInvocation;
use crate::command_safety::PowershellResolutionState;
use crate::command_safety::parse_powershell_invocation;
use crate::command_safety::powershell_script_commands;
use crate::command_safety::try_parse_powershell_ast_analysis;

use crate::command_safety::try_parse_powershell_ast_analysis_with_resolution;
use crate::command_safety::try_parse_powershell_ast_commands;
use crate::shell_detect::is_pwsh_executable;
pub use script_wrapping::NATIVE_EXIT_CODE_EPILOGUE;
pub use script_wrapping::NATIVE_EXIT_CODE_PROLOGUE;
pub use script_wrapping::UTF8_OUTPUT_PREFIX;
pub use script_wrapping::exit_deciding_powershell_pipeline;
pub use crate::script_commands::LastPipeline;
pub use script_wrapping::prefix_powershell_script_with_utf8;
pub use script_wrapping::preserve_powershell_native_exit_code;
pub use script_wrapping::report_powershell_native_exit_code;
pub use script_wrapping::script_with_native_exit_code;
pub use script_wrapping::script_with_utf8_output;
pub(crate) use native_executable::trusted_native_executable;
pub(crate) use native_executable::trusted_native_executable_matching;
pub use native_executable::unshadowed_native_executable;
use native_executable::canonical_exe;
use native_executable::env_value_ignore_ascii_case;
use native_executable::native_executable_against_trusted;
use native_executable::native_executable_against_trusted_with_search;
use native_executable::resolve_direct_exe;
use native_executable::same_windows_path;
use native_executable::uses_legacy_windows_native_arguments;
use script_wrapping::has_powershell_preamble;

/// One command invocation of bare words and literal quoted strings: no escapes,
/// expansion, grouping, operators, redirection, comments or statement breaks,
/// and no preamble keyword whose placement rules a prologue would break.
fn is_plain_powershell_command_line(script: &str) -> bool {
    let script = script.trim();
    if script.is_empty() || has_powershell_preamble(script) {
        return false;
    }
    let mut quote = None;
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        // PowerShell treats smart quotes as delimiters, even when mixed with ASCII quotes.
        // Leave such scripts unchanged rather than treating the enclosed syntax as literal.
        if matches!(ch, '\u{2018}'..='\u{201f}') {
            return false;
        }
        if let Some(open) = quote {
            match ch {
                '\n' | '\r' => return false,
                '$' | '`' if open == '"' => return false,
                '"' if open == '"' && chars.peek() == Some(&'"') => return false,
                _ if ch == open => quote = None,
                _ => {}
            }
            continue;
        }
        match ch {
            // A doubled quote is an escape, as above, or an empty argument that is easily lost.
            '"' if chars.peek() == Some(&'"') => return false,
            '\'' | '"' => quote = Some(ch),
            '`' | '$' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '{' | '}' | '@' | '#'
            | ',' | '[' | ']' | '\n' | '\r' => return false,
            _ => {}
        }
    }
    quote.is_none()
}

struct ExtractedPowershellCommand<'a> {
    shell: &'a str,
    script: &'a str,
    script_index: usize,
    script_offset: usize,
    no_profile: bool,
}

impl ExtractedPowershellCommand<'_> {
    fn with_script(&self, command: &[String], script: &str) -> Vec<String> {
        let mut command = command.to_vec();
        command[self.script_index].replace_range(self.script_offset.., script);
        command
    }
}

/// Extract the PowerShell script body from an invocation such as:
///
/// - ["pwsh", "-NoProfile", "-Command", "Get-ChildItem -Recurse | Select-String foo"]
/// - ["powershell.exe", "-Command", "Write-Host hi"]
/// - ["powershell", "-NoLogo", "-NoProfile", "-Command", "...script..."]
///
/// Returns (`shell`, `script`) when the first arg is a PowerShell executable and a
/// `-Command` (or `-c`) flag is present followed by a script string.
pub fn extract_powershell_command(command: &[String]) -> Option<(&str, &str)> {
    let extracted = extract_powershell_command_details(command)?;
    Some((extracted.shell, extracted.script))
}

/// Extract a PowerShell script only when profiles are disabled and the requested wrapper resolves
/// to the trusted host.
///
/// This is intended for user-facing summaries that would otherwise hide the executable that will
/// actually run. Syntax-only consumers should use [`extract_powershell_command`] instead.
pub(crate) fn extract_trusted_noprofile_powershell_command(
    command: &[String],
) -> Option<(&str, &str)> {
    let (shell, script) = extract_noprofile_powershell_command(command)?;
    is_trusted_powershell_executable(shell).then_some((shell, script))
}

/// Extract an exact-shape PowerShell command only when profiles are explicitly disabled.
pub fn extract_noprofile_powershell_command(command: &[String]) -> Option<(&str, &str)> {
    let extracted = extract_powershell_command_details(command)?;
    extracted
        .no_profile
        .then_some((extracted.shell, extracted.script))
}

/// Return whether this executable resolves to the independently selected trusted PowerShell host.
pub fn is_trusted_powershell_executable(executable: &str) -> bool {
    crate::command_safety::is_trusted_powershell_host(executable)
}

pub fn is_trusted_powershell_executable_in_state(
    executable: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> bool {
    crate::command_safety::trusted_powershell_host_path(executable).is_some_and(|trusted| {
        native_executable_against_trusted(executable, cwd, env, &trusted).is_some()
    })
}

fn extract_powershell_command_details(
    command: &[String],
) -> Option<ExtractedPowershellCommand<'_>> {
    if command.len() < 2 {
        return None;
    }

    let shell = &command[0];
    let basename = shell.rsplit(['/', '\\']).next()?;
    // Explicit argv can name legacy PowerShell; its syntax remains opaque to
    // the trusted parser, which only certifies the installed pwsh host.
    if !is_pwsh_executable(shell)
        && !basename.eq_ignore_ascii_case("powershell")
        && !basename.eq_ignore_ascii_case("powershell.exe")
    {
        return None;
    }

    let PowershellInvocation::InlineCommand { script, no_profile } =
        parse_powershell_invocation(&command[1..])
    else {
        return None;
    };
    let script_index = command.len() - 1;
    Some(ExtractedPowershellCommand {
        shell,
        script,
        script_index,
        script_offset: command[script_index].len() - script.len(),
        no_profile,
    })
}

/// Parse the script body from a top-level PowerShell wrapper into argv-like commands.
///
/// This exact-shape parser is used by non-approval consumers such as command preflight. Approval
/// and execution-policy decisions must use the `-NoProfile` variant below.
pub fn parse_powershell_command_into_plain_commands(
    command: &[String],
) -> Option<Vec<Vec<String>>> {
    let extracted = extract_powershell_command_details(command)?;
    try_parse_powershell_ast_commands(extracted.shell, extracted.script)
}

/// What the script of a PowerShell launch starts, as far as its text tells: a profile can change
/// what a word means, and a word that PowerShell would compute stands in its source form. This can
/// hold a command back, but it never allows one.
pub fn recognized_powershell_commands(command: &[String]) -> Option<Vec<Vec<String>>> {
    let extracted = extract_powershell_command_details(command)?;
    powershell_script_commands(extracted.shell, extracted.script).map(|script| script.commands)
}

/// Inspect one literal native command, including canonical decimal integers.
/// This proof is only for resource admission: it must not authorize direct
/// execution rewrites or authenticate runner receipts.
pub fn standalone_powershell_inspection_argv(script: &str) -> Option<Vec<String>> {
    try_parse_powershell_ast_analysis(
        &crate::PowershellAnalysisScope::selected_executable(),
        script,
    )?
    .inspection_argv
}

/// Parse an exact-shape PowerShell command only when profiles are disabled, as required by
/// approval and execution-policy decisions that depend on the parsed command being equivalent to
/// the command that will actually run.
pub fn parse_noprofile_powershell_command_into_plain_commands(
    command: &[String],
) -> Option<Vec<Vec<String>>> {
    let (shell, script) = extract_noprofile_powershell_command(command)?;
    try_parse_powershell_ast_commands(shell, script)
}

/// Parse a profile-free wrapper only after checking the same trusted host
/// against the final child environment and working directory.
pub fn parse_noprofile_powershell_command_into_plain_commands_in_state(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<Vec<Vec<String>>> {
    let (shell, script) = extract_noprofile_powershell_command(command)?;
    let verify_final_host = final_powershell_host_check(shell, cwd, env)?;
    let analysis =
        try_parse_powershell_ast_analysis_with_resolution(shell, script, None, verify_final_host)?;
    Some(analysis.commands)
}

/// Return the semantic argv candidate for a single literal PowerShell native command.
///
/// This only classifies syntax and active native-argument mode. Callers must still prove native
/// executable resolution against their final working directory and child environment immediately
/// before spawning the command.
pub fn parse_noprofile_powershell_command_into_direct_argv(
    command: &[String],
) -> Option<PowershellDirectArgvCandidate> {
    let (shell, script) = extract_noprofile_powershell_command(command)?;
    try_parse_powershell_ast_analysis(shell, script)?.direct_argv
}

/// A direct argv proven equivalent to a literal PowerShell native invocation in one final
/// working-directory and child-environment state.

#[derive(Debug, PartialEq, Eq)]
pub struct ProvenPowershellDirectArgv {
    command: Vec<String>,
    classified_command: Vec<String>,
    cwd: PathBuf,
    env: HashMap<String, String>,
}

impl ProvenPowershellDirectArgv {
    /// Borrow the proven canonical command for an internal policy compatibility check.
    ///
    /// The proof must still be consumed with [`Self::into_command_for_state`] before execution.
    pub fn command_for_policy(&self) -> &[String] {
        &self.command
    }

    /// Consume this proof only if the execution state is still exactly the state that was proven.
    pub fn into_command_for_state(
        self,
        classified_command: &[String],
        cwd: &Path,
        env: &HashMap<String, String>,
    ) -> Option<Vec<String>> {
        (self.classified_command == classified_command && self.cwd == cwd && self.env == *env)
            .then_some(self.command)
    }
}

/// Reclassify an exact-shape `-NoProfile -Command` invocation and prove that PowerShell and KD4's
/// direct executable lookup select the same canonical `.exe` in the supplied final execution
/// state. The returned command executes that canonical path and never performs another name lookup.
pub fn prove_noprofile_powershell_command_as_direct_argv(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<ProvenPowershellDirectArgv> {
    let (shell, script) = extract_noprofile_powershell_command(command)?;
    let resolution_state = powershell_resolution_state(cwd, env)?;
    let verify_final_host = final_powershell_host_check(shell, cwd, env)?;
    let analysis = try_parse_powershell_ast_analysis_with_resolution(
        shell,
        script,
        Some(&resolution_state),
        verify_final_host,
    )?;
    let candidate = analysis.direct_argv?;
    let powershell_path = canonical_exe(Path::new(&analysis.resolved_application?))?;
    let direct_path = resolve_direct_exe(&candidate.argv[0], &resolution_state.path)?;
    if !same_windows_path(&powershell_path, &direct_path) {
        return None;
    }
    if candidate.native_argument_mode == "Windows"
        && uses_legacy_windows_native_arguments(&powershell_path)
    {
        return None;
    }

    let mut direct_command = Vec::with_capacity(candidate.argv.len());
    direct_command.push(powershell_path.to_str()?.to_owned());
    direct_command.extend(candidate.argv.into_iter().skip(1));
    Some(ProvenPowershellDirectArgv {
        command: direct_command,
        classified_command: command.to_vec(),
        cwd: cwd.to_path_buf(),
        env: env.clone(),
    })
}

fn powershell_resolution_state(
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<PowershellResolutionState> {
    let cwd = cwd.to_str()?;
    let path = env_value_ignore_ascii_case(env, "PATH")?;
    let pathext = env_value_ignore_ascii_case(env, "PATHEXT")?;
    // Avoid copying state that cannot fit even before JSON escaping.
    if !PowershellResolutionState::inputs_fit(cwd.len() + path.len() + pathext.len()) {
        return None;
    }
    Some(PowershellResolutionState {
        cwd: cwd.to_owned(),
        path: path.to_owned(),
        pathext: pathext.to_owned(),
    })
}

fn final_powershell_host_check(
    shell: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<impl FnOnce(&Path) -> bool + Send + 'static> {
    if !cwd.is_absolute() {
        return None;
    }
    let (path, pathext) = if Path::new(shell).is_absolute() {
        (None, None)
    } else {
        (
            Some(env_value_ignore_ascii_case(env, "PATH")?),
            Some(env_value_ignore_ascii_case(env, "PATHEXT")?),
        )
    };
    if !PowershellResolutionState::inputs_fit(
        shell.len() + cwd.as_os_str().len() + path.map_or(0, str::len) + pathext.map_or(0, str::len),
    ) {
        return None;
    }
    let shell = shell.to_owned();
    let cwd = cwd.to_path_buf();
    let path = path.map(str::to_owned);
    let pathext = pathext.map(str::to_owned);
    Some(move |trusted: &Path| {
        native_executable_against_trusted_with_search(
            &shell,
            &cwd,
            path.as_deref(),
            pathext.as_deref(),
            trusted,
        )
        .is_some()
    })
}
