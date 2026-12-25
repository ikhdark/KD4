//! Owns when exit code one means a normal negative answer.

use std::path::Path;

use codex_shell_command::git::GlobalOption;

use crate::command_syntax::rg_argv_commands;
use super::rg_arguments::RgArgumentRoles;

// Admission recognizes aliases and shell shims too, but their exit codes
// do not establish a native ripgrep outcome.
pub(super) fn native_rg_argv(argv: &[String]) -> bool {
    argv.first().and_then(|program| Path::new(program).file_name()?.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("rg") || name.eq_ignore_ascii_case("rg.exe"))
}

/// Classify an attributable search exit without filesystem probes or result reuse.
pub fn rg_search_no_match_eligible(command: &[String], shell_wrapper_is_owned: bool) -> bool {
    rg_search_no_match_for_launch(command, shell_wrapper_is_owned, false)
}

/// Only a direct launch with closed stdin can disambiguate rg's implicit root.
pub fn rg_search_no_match_for_launch(
    command: &[String],
    shell_wrapper_is_owned: bool,
    stdin_closed: bool,
) -> bool {
    // Explicit shell argv keeps the shell's exit status. Only an actual rg
    // process or an owned PowerShell wrapper can attribute exit 1 to rg.
    if !shell_wrapper_is_owned && !native_rg_argv(command) {
        return false;
    }
    let Ok(commands) = rg_argv_commands(command) else { return false };
    let [argv] = commands.as_slice() else { return false };
    if !native_rg_argv(argv) { return false; }
    let roles = RgArgumentRoles::parse_with_input(argv, shell_wrapper_is_owned || !stdin_closed);
    // Ignore-file dependencies affect result reuse, not rg's exit-status contract.
    // Keep stdin and executable transforms excluded; exact terminal streams and
    // empty stderr are checked by the command owner before accepting exit 1.
    roles.searches
        && !roles.uses_stdin
        && !roles.has_path_list
        // Only direct argv has the prepared process environment unchanged.
        // The launch owner vetoes ambient configs before selecting the search window.
        && (codex_shell_command::is_safe_command::is_known_safe_direct_argv(argv)
            || (!shell_wrapper_is_owned
                && codex_shell_command::is_safe_command::plain_rg_status_candidate(argv)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitOne {
    NoMatch,
    Differences,
    GitNoIndex,
    FormatCheck,
}

/// Only direct, attributed launches. Parse flags before the path separator;
/// never infer an outcome from a shell command line or diagnostic text alone.
pub fn exit_one_candidate(argv: &[String], image: &str) -> Option<ExitOne> {
    let argv = if image.eq_ignore_ascii_case("rustup.exe") {
        crate::command_preflight::formatter::rustup_child(argv).unwrap_or(argv)
    } else {
        argv
    };
    let name = Path::new(argv.first()?).file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    // Windows rustup proxies can be symlinks: the created image is rustup.exe
    // even though argv[0] selects rustfmt or cargo. This only enables formatter
    // diagnostics; the exact stream checks and failed exit remain authoritative.
    let formatter_proxy = matches!(name, "rustfmt" | "cargo")
        && image.eq_ignore_ascii_case("rustup.exe");
    if !formatter_proxy && !image.eq_ignore_ascii_case(&format!("{name}.exe")) {
        return None;
    }
    let mut args = &argv[1..];
    if name == "cargo"
        && let [toolchain, rest @ ..] = args
        && toolchain.starts_with('+')
        && toolchain.len() > 1
    {
        args = rest;
    }
    if name == "git" {
        // Only skip globals that cannot consume a value or change the exit contract.
        let (index, _) = codex_shell_command::git::subcommand(args, |_, option| {
            matches!(option, GlobalOption::NoOptionalLocks | GlobalOption::NoPager)
        })?;
        args = &args[index..];
    }
    let first = args.first()?.as_str();
    let has = |flag: &str| args.iter().take_while(|arg| arg.as_str() != "--").any(|arg| arg == flag);
    match name {
        "git" if first == "diff" && has("--no-index") => Some(ExitOne::GitNoIndex),
        "git" if first == "diff" && (has("--exit-code") || has("--quiet")) =>
            Some(ExitOne::Differences),
        "diff" | "cmp" | "fc" if args.len() >= 2 => Some(ExitOne::Differences),
        "git" if matches!(first, "grep" | "check-ignore") && args.len() >= 2 => Some(ExitOne::NoMatch),
        "grep" | "findstr" => Some(ExitOne::NoMatch),
        "rustfmt" if has("--check") => Some(ExitOne::FormatCheck),
        "cargo" if first == "fmt" && args.iter().any(|arg| arg == "--check") => Some(ExitOne::FormatCheck),
        _ => None,
    }
}
