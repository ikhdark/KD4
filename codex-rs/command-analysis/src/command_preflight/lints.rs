//! Detect invocation issues and propose retries without applying repairs.

use super::CommandPreflightIssue;
use super::CommandPreflightIssueCode;
use super::CommandPreflightRejected;
use super::CommandPreflightRetry;
use crate::command_search::rg_search_path_operands;
use crate::command_search::rg_search_paths_after_separator;
use crate::command_syntax::CommandSyntax;
use crate::command_syntax::argv_commands;
use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::is_rg_or_grep;
use crate::command_syntax::is_rg_program;
use crate::command_syntax::matches_ignore_ascii_case;
use crate::command_syntax::program_name;
use crate::command_syntax::rg_option_consumes_next;

const CORRECT_SCRIPT_SYNTAX: &str =
    "Correct the script syntax. Changing to script_body cannot repair invalid source.";
const MOVE_OPTIONS_AHEAD: &str =
    "move the options written after `--` ahead of it, for example `rg --glob \"*.md\" -- PATTERN PATH`.";
const RESOLVE_ONE_OF_SEVERAL_ROOTS: &str =
    "keep the other roots unchanged. Resolve the wildcard to explicit paths; a shared --glob would filter the other roots too.";
const RESOLVE_ONLY_ROOT: &str =
    "resolve the wildcard to explicit paths. Only for a recursive search, use the parent with --glob, e.g. `rg --files src --glob \"**/*.rs\"`.";

pub(super) fn preflight_command_issue(command: &[String]) -> Result<(), CommandPreflightIssue> {
    preflight_command_issues(command, /*literal_glob_advisories*/ None).map(drop)
}

/// With `literal_glob_advisories`, a literal `rg` glob path is collected
/// instead of rejecting the command. A script's other commands still produce
/// useful output, and `rg` reports the missing path itself.
pub(super) fn preflight_command_issues(
    command: &[String],
    mut literal_glob_advisories: Option<&mut Vec<CommandPreflightIssue>>,
) -> Result<Vec<Vec<String>>, CommandPreflightIssue> {
    let syntax = direct_shell_syntax(command);
    if command.first().is_some_and(codex_shell_command::shell_detect::is_pwsh_executable)
        && let Some(diagnostic) = codex_shell_command::powershell_command_syntax_error(command)
    {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::PowerShellSyntax,
            CommandPreflightRejected::Argv(command.to_vec()),
            format!(
                "PowerShell reported invalid script syntax; no command was started.\n{diagnostic}"
            ),
            Some(
                CORRECT_SCRIPT_SYNTAX
                    .into(),
            ),
            None,
        ));
    }
    // Parsing here locates commands for preflight; the target shell owns script
    // syntax and expansion. Heuristic quote/name/path checks can reject valid scripts.
    let argv_commands = argv_commands(command, syntax).unwrap_or_default();

    for argv in &argv_commands {
        // A basename cannot prove that a native executable does not exist.
        if let Some(advisories) = literal_glob_advisories.as_deref_mut()
            && let Err(issue) = lint_direct_argv_powershell_cmdlet(argv, syntax)
        {
            advisories.push(issue);
        }
        lint_known_flag_typos(argv)?;
        if let Err(issue) = lint_rg_literal_glob_paths(argv, syntax) {
            match literal_glob_advisories.as_deref_mut() {
                Some(advisories) => advisories.push(issue),
                None => return Err(issue),
            }
        }
    }

    Ok(argv_commands)
}

fn lint_known_flag_typos(argv: &[String]) -> Result<(), CommandPreflightIssue> {
    let Some(program) = argv.first().map(|program| program_name(program)) else {
        return Ok(());
    };
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') {
            index += 1;
            continue;
        }
        if let Some((bad, good)) = known_flag_fix(program, arg) {
            let suggested = suggested_argv(argv, index, good);
            return Err(CommandPreflightIssue::reject(
                CommandPreflightIssueCode::KnownFlagTypo,
                CommandPreflightRejected::Argv(argv.to_vec()),
                format!("`{program}` has no `{bad}` flag."),
                None,
                retry_argv_from_command(&suggested),
            ));
        }
        // Only continue through options whose arity is established. In
        // particular, a dash-prefixed regexp is data after -e/--regexp.
        if is_rg_or_grep(program) {
            if rg_option_consumes_next(arg) {
                index += 2;
                continue;
            }
            if !arg.starts_with("--") && arg.len() > 2 {
                let mut consumes_next = false;
                for (offset, flag) in arg[1..].char_indices() {
                    if rg_option_consumes_next(&format!("-{flag}")) {
                        consumes_next = offset + flag.len_utf8() == arg.len() - 1;
                        break;
                    }
                }
                index += if consumes_next { 2 } else { 1 };
                continue;
            }
        }
        if arg.contains('=')
            || matches!(
                arg.as_str(),
                "-n" | "-i"
                    | "-l"
                    | "-L"
                    | "-F"
                    | "-w"
                    | "-x"
                    | "-v"
                    | "-q"
                    | "--files"
                    | "--hidden"
                    | "--no-ignore"
                    | "--ignore-case"
                    | "--line-number"
                    | "--fixed-strings"
                    | "--files-with-matches"
            )
        {
            index += 1;
        } else {
            // An unknown option may consume the next argument. Let the actual
            // program interpret it instead of guessing at a later repair.
            break;
        }
    }

    Ok(())
}

fn lint_rg_literal_glob_paths(
    argv: &[String],
    syntax: Option<CommandSyntax>,
) -> Result<(), CommandPreflightIssue> {
    if (!cfg!(windows) && syntax.is_none()) || syntax == Some(CommandSyntax::Posix) {
        return Ok(());
    }

    // Share argument roles with search scoping so explicit patterns, short
    // option clusters, and metadata modes cannot be mistaken for path operands.
    if !argv.first().is_some_and(|program| is_rg_program(program)) {
        return Ok(());
    }
    // Name the misplaced option. Advice to use `--glob` cannot correct a
    // command that already does.
    if let Some((option, moved)) = rg_glob_option_after_separator(argv) {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::RgLiteralGlobPath,
            CommandPreflightRejected::Argv(argv.to_vec()),
            format!(
                "`rg` stops reading options at `--`; `{option}` after it is read as a literal path, not as an option."
            ),
            Some(
                MOVE_OPTIONS_AHEAD
                    .to_string(),
            ),
            moved.and_then(|moved| retry_argv_from_command(&moved)),
        ));
    }
    let operands = rg_search_path_operands(&[argv.to_vec()]).unwrap_or_default();
    for arg in &operands {
        if looks_like_unexpanded_glob_path(arg) {
            let arg = super::truncate(arg);
            let shell_detail = |shell: &str| {
                format!(
                    "{shell} does not POSIX-expand native-command wildcard path arguments; `rg` receives `{arg}` as a literal path."
                )
            };
            let detail = match syntax {
                Some(CommandSyntax::PowerShell) => shell_detail("PowerShell"),
                Some(CommandSyntax::Cmd) => shell_detail("cmd"),
                _ => format!(
                    "`rg` direct argv path arguments are not shell-expanded; `{arg}` is passed as a literal path."
                ),
            };
            return Err(CommandPreflightIssue::reject(
                CommandPreflightIssueCode::RgLiteralGlobPath,
                CommandPreflightRejected::Argv(argv.to_vec()),
                detail,
                Some(if operands.len() > 1 {
                    RESOLVE_ONE_OF_SEVERAL_ROOTS.to_string()
                } else {
                    RESOLVE_ONLY_ROOT.to_string()
                }),
                None,
            ));
        }
    }

    Ok(())
}

/// The first glob option written after `--` whose value is a wildcard this
/// lint already treats as a literal path, so the option reading is the only
/// one that can work. With it comes the argv that moves those options ahead
/// of the separator, when every dash-prefixed path operand after it is a glob
/// or numeric match-count option with its value. Any other one may be a real
/// path, and the caller corrects the command.
pub(super) fn rg_glob_option_after_separator(argv: &[String]) -> Option<(&str, Option<Vec<String>>)> {
    let (separator, paths) = rg_search_paths_after_separator(argv)?;
    let mut moved = Vec::new();
    let mut misplaced_glob = None;
    let mut all_movable = true;
    let mut position = 0;
    while let Some(&index) = paths.get(position) {
        position += 1;
        let arg = argv[index].as_str();
        if !arg.starts_with('-') {
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg, None),
        };
        // A separate dash-prefixed operand may be a literal path or
        // another option, not a glob value. Inline values are unambiguous.
        let value = inline.or_else(|| {
            paths
                .get(position)
                .filter(|&&next| next == index + 1)
                .map(|&next| argv[next].as_str())
                .filter(|value| !value.starts_with('-'))
        });
        let movable = match (flag, value) {
            ("-g" | "--glob" | "--iglob" | "-G" | "--glob-not", Some(value)) => {
                if misplaced_glob.is_none() && looks_like_unexpanded_glob_path(value) {
                    misplaced_glob = Some(arg);
                }
                true
            }
            ("-m" | "--max-count", Some(value)) => {
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
            }
            _ => false,
        };
        if !movable {
            all_movable = false;
            continue;
        }
        moved.push(index);
        if inline.is_none() {
            moved.push(index + 1);
            position += 1;
        }
    }
    let option = misplaced_glob?;
    let repaired = all_movable.then(|| {
        let mut repaired = argv[..separator].to_vec();
        repaired.extend(moved.iter().map(|&index| argv[index].clone()));
        repaired.extend(
            argv.iter()
                .enumerate()
                .skip(separator)
                .filter(|(index, _)| !moved.contains(index))
                .map(|(_, arg)| arg.clone()),
        );
        repaired
    });
    Some((option, repaired))
}

fn lint_direct_argv_powershell_cmdlet(
    argv: &[String],
    syntax: Option<CommandSyntax>,
) -> Result<(), CommandPreflightIssue> {
    if syntax.is_some() {
        return Ok(());
    }

    if argv
        .first()
        .is_some_and(|program| program.contains(['/', '\\']))
    {
        return Ok(());
    }

    let Some(program) = argv.first().map(|program| program_name(program)) else {
        return Ok(());
    };

    // Direct argv can legitimately target an executable whose name happens to
    // have PowerShell's Verb-Noun shape. Reject only names that are actually in
    // the cmdlet/alias allowlist; the broader shape heuristic is useful only
    // while diagnosing a script for the wrong shell.
    if is_known_powershell_cmdlet(program) || is_known_powershell_alias(program) {
        return Err(CommandPreflightIssue::reject(
            CommandPreflightIssueCode::DirectArgvPowerShellCmdlet,
            CommandPreflightRejected::Argv(argv.to_vec()),
            format!(
                "`{program}` also names a PowerShell cmdlet or alias. If no native executable resolves, use explicit PowerShell source; the direct invocation is unchanged."
            ),
            None,
            Some(CommandPreflightRetry::PowerShellScript {
                script_body: powershell_join_args(argv),
            }),
        ));
    }

    Ok(())
}

fn known_flag_fix<'a>(program: &str, arg: &'a str) -> Option<(&'a str, &'static str)> {
    let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
    let program_lower = program.to_ascii_lowercase();
    let flag_lower = flag.to_ascii_lowercase();
    match (program_lower.as_str(), flag_lower.as_str()) {
        ("rg" | "rga", "--ignorecase") => Some((flag, "--ignore-case")),
        ("rg" | "rga", "--files-with-match") => Some((flag, "--files-with-matches")),
        ("grep", "--ignorecase") => Some((flag, "--ignore-case")),
        ("cargo", "--pakage") => Some((flag, "--package")),
        ("npm", "--workpace") => Some((flag, "--workspace")),
        ("pytest", "--max-fail") => Some((flag, "--maxfail")),
        ("get-childitem", "-recuse") => Some((flag, "-Recurse")),
        ("select-string", "-patern") => Some((flag, "-Pattern")),
        ("select-string", "-casesensitve") => Some((flag, "-CaseSensitive")),
        _ => None,
    }
}

fn suggested_argv(argv: &[String], index: usize, good: &str) -> Vec<String> {
    let mut suggested = argv.to_vec();
    suggested[index] = argv[index]
        .split_once('=')
        .map_or_else(|| good.to_string(), |(_, value)| format!("{good}={value}"));
    suggested
}

fn retry_argv_from_command(command: &[String]) -> Option<CommandPreflightRetry> {
    let (program, args) = command.split_first()?;
    Some(CommandPreflightRetry::Argv {
        program: program.clone(),
        args: args.to_vec(),
    })
}

fn powershell_join_args(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if is_bare_powershell_arg(arg) {
                arg.clone()
            } else {
                format!(
                    "'{}'",
                    codex_shell_command::escape_powershell_single_quoted(arg)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_bare_powershell_arg(arg: &str) -> bool {
    !arg.is_empty()
        && arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | '=' | ':'))
}

fn looks_like_unexpanded_glob_path(arg: &str) -> bool {
    codex_utils_absolute_path::has_path_wildcards(arg)
        && !arg.starts_with("http://")
        && !arg.starts_with("https://")
}

fn is_known_powershell_cmdlet(command: &str) -> bool {
    matches_ignore_ascii_case(
        command,
        &[
            "Get-ChildItem",
            "Get-Content",
            "Set-Content",
            "Select-String",
            "Remove-Item",
            "Move-Item",
            "Copy-Item",
            "New-Item",
            "Test-Path",
            "Resolve-Path",
            "Start-Process",
            "Invoke-WebRequest",
            "Invoke-RestMethod",
        ],
    )
}

fn is_known_powershell_alias(command: &str) -> bool {
    matches_ignore_ascii_case(
        command,
        &[
            "gal", "gci", "gcm", "gc", "gl", "gp", "gps", "gu", "gv", "gwmi", "ii", "irm", "iwr",
            "mi", "ni", "ri", "rvpa", "saps", "sp",
        ],
    )
}
