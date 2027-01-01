//! Owns when exit code one means a normal negative answer.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::git::GlobalOption;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::Declarations;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::argv_contents;
use codex_shell_command::launch::is_shell;
use codex_shell_command::launch::powershell_commands;
use codex_shell_command::launch::program_name;
use codex_shell_command::powershell::unshadowed_native_executable;
use codex_utils_pty::StartedProgram;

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

/// Commands that only read, shape or print data, and say on stderr when they cannot. None starts a
/// program that its arguments name, and none gives a verdict through its exit code alone.
const READERS: &[&str] = &[
    "compare-object", "convertfrom-csv", "convertfrom-json", "convertto-csv", "convertto-json",
    "format-hex", "format-list", "format-table", "format-wide", "get-acl", "get-childitem",
    "get-ciminstance", "get-command", "get-content", "get-date", "get-filehash", "get-item", "get-itemproperty",
    "get-location", "get-member", "get-nettcpconnection", "get-process", "get-psdrive", "get-service", "get-unique",
    "get-variable", "get-winevent", "group-object", "import-csv", "join-path",
    "out-host", "out-null", "resolve-path", "split-path", "start-sleep", "test-path", "write-host", "write-output",
    "cat", "dir", "echo", "findstr", "fl", "foreach", "ft", "gc", "gci", "gi", "gp", "gps",
    "grep", "group", "head", "ls", "ps", "pwd", "rg", "sleep", "tail", "type", "wc", "write",
];

/// The same for commands that write, move or remove data. What they could not do is a failure, so
/// they must not hide it.
const WRITERS: &[&str] = &[
    "add-content", "copy-item", "export-csv", "move-item", "new-item", "out-file", "remove-item", "rename-item",
    "set-content", "tee-object", "copy", "cp", "del", "md", "mkdir", "move", "mv", "ri", "rm", "tee",
];

/// Whether the text alone shows that nothing of a command is left open when a later search decides the
/// exit code. Anything that is not known to work on data alone may be a check or a build.
fn only_reads(found: &FoundCommand) -> bool {
    const GIT_VERDICTS: &[&str] = &["--exit-code", "--no-index", "--quiet"];
    let Some(program) = found.argv.first().map(|program| program.to_ascii_lowercase()) else { return false };
    // A name with a path can be a program of the project.
    let name = program.strip_suffix(".exe").unwrap_or(&program);
    found.class == CommandClass::Utility
        && match name {
            "git" => git_argv_only_observes(&found.argv)
                && !found.argv.iter().any(|arg| GIT_VERDICTS.contains(&arg.as_str())),
            _ => READERS.contains(&name) || ROW_CMDLETS.contains(&name),
        }
}

fn is_writer(name: &str) -> bool {
    WRITERS.iter().any(|writer| name.eq_ignore_ascii_case(writer))
}

/// Whether the exit code of this program can hide a failure of what it was told to run. That of a
/// shell is the code of its last command, so the others in its text must only read.
fn hides_a_verdict(found: &FoundCommand) -> bool {
    /// They pass their text to a shell that nobody observes.
    const OUTSIDE: &[&str] = &["ssh", "wsl"];
    let Some((program, args)) = found.argv.split_first() else { return true };
    if !found.argv.iter().any(|word| is_shell(word)) && !OUTSIDE.contains(&program_name(program).as_str()) {
        return false;
    }
    // A word that the outer script computes stands here in its source form.
    let is_computed = args.iter().any(|word| word.contains(['$', '`', '(', '@', '{', ',']));
    let commands = argv_contents(&found.argv, &Declarations::default).commands;
    let is_exit = |inner: &FoundCommand| inner.argv.first().is_some_and(|name| name.eq_ignore_ascii_case("exit"));
    is_computed || commands.is_empty() || !commands.iter().all(|inner| is_exit(inner) || only_reads(inner))
}

/// A PowerShell script that a search ends. Its exit code 1 is the answer of that search once the
/// programs of the script have shown that nothing before it failed.
#[derive(Clone, Debug)]
pub struct ScriptSearch {
    /// The program of each command whose failure only its own exit code can show.
    unproven: Vec<PathBuf>,
}

/// The script of an owned launch in `cwd`, if a search ends it and everything else in it can show
/// whether it failed. That holds only for a launch that reports the code of its last native command,
/// with empty stderr and closed stdin.
pub fn script_ending_with_rg_search(
    command: &[String], cwd: &Path, environment: &HashMap<String, String>,
) -> Option<ScriptSearch> {
    let last = codex_shell_command::powershell::exit_deciding_powershell_pipeline(command)?;
    if last.silenced.iter().any(|name| is_writer(name)) {
        return None;
    }
    let is_search = last.commands.into_iter().enumerate().all(|(index, words)| {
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
    });
    let (_, script) = codex_shell_command::powershell::extract_powershell_command(command).filter(|_| is_search)?;
    // As they stand in the script: what a wrapper or a recipe starts says nothing about itself.
    let commands = powershell_commands(script);
    let is_harmless = |found: &FoundCommand| {
        only_reads(found) || found.class == CommandClass::Utility && found.argv.first().is_some_and(|name| is_writer(name))
    };
    let unproven = commands.iter().filter(|found| !is_harmless(found))
        .map(|found| {
            let name = found.argv.first().filter(|_| !hides_a_verdict(found))?;
            unshadowed_native_executable(name, &found.place.directory(cwd), environment)
        })
        .collect::<Option<Vec<_>>>()?;
    if commands.is_empty() || !unproven.is_empty() && changes_program_search(script) {
        return None;
    }
    Some(ScriptSearch { unproven })
}

/// After that a name can stand for another program, or for a script.
fn changes_program_search(script: &str) -> bool {
    script.to_ascii_lowercase().replace(['\\', '/'], "").contains("env:path")
}

impl ScriptSearch {
    /// Whether all programs of the script did their work and the last one is a search that found nothing.
    /// `programs` is everything that the launch started, in that order.
    pub fn found_nothing(&self, programs: &[StartedProgram]) -> bool {
        let Some((shell, programs)) = programs.split_first() else { return false };
        let mut last_missed = false;
        for program in programs {
            let name = program.details.image.file_name().unwrap_or_default().to_string_lossy();
            if name.eq_ignore_ascii_case(CONSOLE_HOST) {
                continue;
            }
            let exit = program.end.map(|(_, code)| code);
            last_missed = exit == Some(1) && name.eq_ignore_ascii_case(SEARCH_IMAGE);
            // PowerShell stops a program that it started with -1 once its reader has enough lines.
            let was_stopped = exit == Some(-1) && program.details.parent == shell.details.id;
            if !last_missed && !was_stopped && exit != Some(0) {
                return false;
            }
        }
        last_missed && self.unproven.iter().all(|file| {
            let starts = programs.iter().filter(|program| {
                program.details.image.as_os_str().eq_ignore_ascii_case(dunce::simplified(file).as_os_str())
            });
            let commands = self.unproven.iter().filter(|other| *other == file).count();
            starts.clone().all(|program| program.end.is_some_and(|(_, code)| code == 0))
                && starts.filter(|program| program.details.parent == shell.details.id).count() >= commands
        })
    }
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
