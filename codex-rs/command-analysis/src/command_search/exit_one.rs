//! Owns when exit code one means a normal negative answer.

use std::path::Path;

use codex_shell_command::git::GlobalOption;

use crate::command_syntax::rg_argv_commands;
use crate::shell_output_summary::powershell_command_segments;
use super::rg_arguments::RgArgumentRoles;

/// Behind a search in its pipeline they leave the exit code of the search.
const KEEPS_EXIT: &[&str] =
    &["out-string", "rg", "rg.exe", "select", "select-object", "select-string", "sls", "sort", "sort-object"];
/// They can end a script before its last statement.
const ENDS_SCRIPT: &[&str] = &["break", "continue", "exit", "return", "throw", "trap"];
const DISCARDED_ERRORS: &str = "2>$null";
/// Windows starts it beside a console program.
const CONSOLE_HOST: &str = "conhost.exe";
const SEARCH_IMAGE: &str = "rg.exe";

// Admission recognizes aliases and shell shims too, but their exit codes
// do not establish a native ripgrep outcome.
pub(super) fn native_rg_argv(argv: &[String]) -> bool {
    argv.first().and_then(|program| Path::new(program).file_name()?.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("rg") || name.eq_ignore_ascii_case("rg.exe"))
}

/// Classify an attributable search exit without filesystem probes or result reuse.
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

/// Whether the last statement of a PowerShell script is an rg search. PowerShell turns any failing code
/// into 1, and something before the search can have failed too, so this alone proves no empty search: the
/// command owner also needs the exit codes of the programs that ran.
pub fn ends_with_rg_search(script: &str) -> bool {
    let script = script.trim_end_matches(|char: char| char == ';' || char.is_whitespace());
    let Some(segments) = powershell_command_segments(script) else { return false };
    let first_word = |segment: &str| {
        segment.split_whitespace().next().unwrap_or_default().trim_end_matches(['}', ')']).to_ascii_lowercase()
    };
    if segments.iter().any(|segment| ENDS_SCRIPT.contains(&first_word(segment).as_str())) {
        return false;
    }
    let before = |segment: &str| script[..segment.as_ptr() as usize - script.as_ptr() as usize].chars().next_back();
    let starts_statement = |segment: &&str| matches!(before(segment), None | Some(';' | '\n' | '\r'));
    let Some((search, rest)) = segments.iter().rposition(starts_statement).and_then(|at| segments[at..].split_first())
    else {
        return false;
    };
    let keeps_exit = |segment: &&str| before(segment) == Some('|') && KEEPS_EXIT.contains(&first_word(segment).as_str());
    if !rest.iter().all(keeps_exit) || closes_block(search) || rest.iter().any(|segment| closes_block(segment)) {
        return false;
    }
    let search = search.trim();
    let search = search.strip_suffix(DISCARDED_ERRORS).unwrap_or(search);
    codex_shell_command::launch::standalone_argv(search).is_some_and(|argv| {
        let roles = RgArgumentRoles::parse_with_input(&argv, /*stdin_may_be_readable*/ true);
        native_rg_argv(&argv) && !roles.uses_stdin && !roles.has_path_list
    })
}

/// Whether the programs of a script, in the order of their start, all did their work and the last one is a
/// search that found nothing. PowerShell stops a program with -1 once its reader has enough lines.
pub fn only_searches_missed<'a>(programs: impl IntoIterator<Item = (&'a Path, Option<i32>)>) -> bool {
    let mut last_missed = false;
    for (image, exit) in programs {
        let name = image.file_name().unwrap_or_default().to_string_lossy();
        if name.eq_ignore_ascii_case(CONSOLE_HOST) {
            continue;
        }
        last_missed = exit == Some(1) && name.eq_ignore_ascii_case(SEARCH_IMAGE);
        if !last_missed && !matches!(exit, Some(0 | -1)) {
            return false;
        }
    }
    last_missed
}

/// Whether a bracket outside quotes ends here that began in an earlier command.
fn closes_block(segment: &str) -> bool {
    let mut quote = None;
    segment.chars().any(|char| match quote {
        Some(open) => {
            if char == open { quote = None; }
            false
        }
        None if matches!(char, '\'' | '"') => {
            quote = Some(char);
            false
        }
        None => matches!(char, '}' | ')'),
    })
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
