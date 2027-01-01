//! Owns when exit code one means a normal negative answer.

use std::path::Path;

use codex_shell_command::git::GlobalOption;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;

use crate::command_mutation::git_argv_only_observes;
use crate::command_syntax::rg_argv_commands;
use super::rg_arguments::RgArgumentRoles;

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

/// Cmdlets that only pick, order, count or print the rows of a search. They write what goes wrong to
/// stderr, and the parser has refused the forms that do not.
const ROW_CMDLETS: &[&str] = &[
    "select-object", "select", "sort-object", "sort", "measure-object", "measure",
    "where-object", "where", "?", "foreach-object", "%", "select-string", "sls", "out-string",
];

/// Commands that only read, shape, print or move data, and say on stderr when they cannot. None
/// starts a program that its arguments name, and none gives a verdict through its exit code alone.
const DATA_COMMANDS: &[&str] = &[
    "add-content", "compare-object", "convertfrom-csv", "convertfrom-json", "convertto-csv", "convertto-json",
    "copy-item", "export-csv", "format-hex", "format-list", "format-table", "format-wide", "get-acl", "get-childitem",
    "get-ciminstance", "get-command", "get-content", "get-date", "get-filehash", "get-item", "get-itemproperty",
    "get-location", "get-member", "get-nettcpconnection", "get-process", "get-psdrive", "get-service", "get-unique",
    "get-variable", "get-winevent", "group-object", "import-csv", "join-path", "move-item", "new-item", "out-file",
    "out-host", "out-null", "remove-item", "rename-item", "resolve-path", "set-content",
    "split-path", "start-sleep", "tee-object", "test-path", "write-host", "write-output",
    "cat", "copy", "cp", "del", "dir", "echo", "findstr", "fl", "foreach", "ft", "gc", "gci", "gi", "gp", "gps",
    "grep", "group", "head", "ls", "md", "mkdir", "move", "mv", "ps", "pwd", "rg", "ri", "rm", "sleep", "tail",
    "tee", "type", "wc", "write",
];

/// Whether nothing of a command is left open when a later search decides the exit code. Anything
/// that is not known to work on data alone may be a check or a build, whose failure would be lost.
fn leaves_no_verdict(found: &FoundCommand) -> bool {
    const GIT_VERDICTS: &[&str] = &["--exit-code", "--no-index", "--quiet"];
    let Some(program) = found.argv.first().map(|program| program.to_ascii_lowercase()) else { return false };
    // A name with a path can be a program of the project.
    let name = program.strip_suffix(".exe").unwrap_or(&program);
    found.class == CommandClass::Utility
        && match name {
            "git" => git_argv_only_observes(&found.argv)
                && !found.argv.iter().any(|arg| GIT_VERDICTS.contains(&arg.as_str())),
            _ => DATA_COMMANDS.contains(&name) || ROW_CMDLETS.contains(&name),
        }
}

/// Whether exit code 1 of an owned PowerShell script is the answer of the search that ends it, and
/// `contents`, all that the script starts, leaves no other verdict open. That holds only for a
/// launch that reports the code of its last native command, with empty stderr and closed stdin.
pub fn script_ends_with_rg_search(command: &[String], contents: &[FoundCommand]) -> bool {
    if !contents.iter().all(leaves_no_verdict) {
        return false;
    }
    let Some(pipeline) = codex_shell_command::powershell::exit_deciding_powershell_pipeline(command) else {
        return false;
    };
    pipeline.into_iter().enumerate().all(|(index, words)| {
        let is_row_cmdlet = words.first().and_then(Option::as_deref).is_some_and(|name| {
            ROW_CMDLETS.iter().any(|cmdlet| name.eq_ignore_ascii_case(cmdlet))
        });
        if is_row_cmdlet {
            return index > 0;
        }
        // A computed word can be an option that hides errors.
        let Some(argv) = words.into_iter().collect::<Option<Vec<_>>>() else { return false };
        let roles = RgArgumentRoles::parse_with_input(&argv, index > 0);
        codex_shell_command::is_safe_command::plain_rg_status_candidate(&argv)
            && roles.searches
            && !roles.hides_errors
            && !roles.has_path_list
            && (index > 0 || !roles.uses_stdin)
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
