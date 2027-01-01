//! Owns `git log -L` with the line numbers of the working tree, which Git counts at `HEAD`.

use std::path::Path;

use codex_git_utils::CommittedLines;
use codex_git_utils::committed_lines;
use codex_shell_command::git;
use codex_shell_command::git::GlobalOption;

use super::CommandPreflightOutcome;
use super::powershell_invocation;
use crate::command_shape::CommandInvocation;

const LINES_MAPPED: &str = "git log -L counts lines at HEAD. These numbers were read as lines of the working tree, which has other lines there, and mapped:";
const LINES_NOT_COMMITTED: &str = "are new in the working tree, so they have no history. git log -L counts lines at HEAD and answers for whatever stands there.";

struct LineRange {
    /// Index of the argument, and what stands before the range in it.
    argument: usize,
    prefix: &'static str,
    start: usize,
    end: usize,
    path: String,
}

/// Every `-L start,end:path` of a log that starts at `HEAD`. None for any other log.
fn ranges(argv: &[String]) -> Option<Vec<LineRange>> {
    let (program, args) = argv.split_first()?;
    if !git::is_git_program(program) {
        return None;
    }
    let plain = |_: &str, option: GlobalOption<'_>| !matches!(option, GlobalOption::Value(_) | GlobalOption::Unknown);
    let (index, name) = git::subcommand(args, plain)?;
    if name != "log" {
        return None;
    }
    let mut found = Vec::new();
    let mut position = index + 2;
    while let Some(argument) = argv.get(position) {
        let (at, prefix, text) = if argument == "-L" {
            position += 1;
            (position, "", argv.get(position)?.as_str())
        } else if let Some(text) = argument.strip_prefix("-L") {
            (position, "-L", text)
        } else if matches!(argument.as_str(), "-n" | "--max-count" | "--format" | "--since" | "--until" | "--author" | "--grep") {
            position += 2;
            continue;
        } else if argument.starts_with('-') && argument != "--" {
            position += 1;
            continue;
        } else {
            // A revision: the numbers are those of its version.
            return None;
        };
        position += 1;
        let (lines, path) = text.split_once(':')?;
        let (start, end) = lines.split_once(',')?;
        let start = start.parse::<usize>().ok()?;
        let end = match end.strip_prefix('+') {
            Some(count) => start.checked_add(count.parse::<usize>().ok()?)?.checked_sub(1)?,
            None => end.parse::<usize>().ok()?,
        };
        // Git takes the path from the working directory.
        let path = if Path::new(path).is_absolute() { path.to_owned() } else { format!("./{path}") };
        found.push(LineRange { argument: at, prefix, start, end, path });
    }
    (!found.is_empty()).then_some(found)
}

/// The command with the lines that its numbers meant, or nothing when they are the same or unknown.
pub(super) async fn map_working_lines(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
) -> Option<CommandPreflightOutcome> {
    let direct = invocation.direct_argv();
    let is_log = |argv: &[String]| argv.iter().any(|argument| argument.contains("-L"));
    let mut argv = match direct {
        Some(argv) => argv,
        None if is_log(command) => {
            codex_shell_command::powershell::parse_noprofile_powershell_command_into_direct_argv(command)?.argv
        }
        None => return None,
    };
    let ranges = ranges(&argv)?;
    let asked = ranges.iter().map(|range| (range.path.clone(), range.start, range.end)).collect();
    let committed = committed_lines(cwd.to_path_buf(), asked).await.ok()?;
    let mut mapped = Vec::new();
    let mut uncommitted = Vec::new();
    for (range, committed) in ranges.iter().zip(committed) {
        let path = range.path.trim_start_matches("./");
        match committed {
            CommittedLines::Lines { start, end } if (start, end) == (range.start, range.end) => {}
            CommittedLines::Lines { start, end } => {
                mapped.push(format!("{path} {},{} -> {start},{end}", range.start, range.end));
                argv[range.argument] = format!("{}{start},{end}:{path}", range.prefix);
            }
            CommittedLines::Uncommitted => uncommitted.push(format!("{path} {},{}", range.start, range.end)),
        }
    }
    let advisory = (!uncommitted.is_empty()).then(|| format!("{} {LINES_NOT_COMMITTED}", uncommitted.join("; ")));
    let repair_notice = (!mapped.is_empty()).then(|| format!("{LINES_MAPPED} {}", mapped.join("; ")));
    if advisory.is_none() && repair_notice.is_none() {
        return None;
    }
    let invocation = if repair_notice.is_none() {
        invocation.clone()
    } else if invocation.is_argv() {
        let (program, args) = argv.split_first()?;
        CommandInvocation::Argv { program: program.clone(), args: args.to_vec() }
    } else {
        powershell_invocation(invocation, &argv)?
    };
    Some(CommandPreflightOutcome { invocation, repair_notice, advisory })
}
