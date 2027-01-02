//! Owns the advisory attached to a finished command that failed in a known way.

use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_shape::CommandInvocation;
use codex_command_analysis::command_shape::powershell_script_failure_advisory;

const RUST_COMPILER_MISMATCH: &str =
    "Rust compiler mismatch: compare rustc -Vv in the Cargo workspace and the launch directory. Use the same installed toolchain as the producer (rustc +<toolchain>); do not clean shared artifacts.";
const RUST_CRATE_NOT_FOUND: &str =
    "Check --extern and any @response file against the same Cargo build. Use matching crate artifacts and include transitive dependency directories (-Ldependency), including proc-macro DLLs. A top-level rlib alone may not resolve.";

pub(super) fn attach_command_failure_advisory(
    response: &mut ExecCommandToolOutput,
    invocation: &CommandInvocation,
) {
    if response.process_id.is_some() {
        return;
    }

    let advisory = match invocation {
        CommandInvocation::Argv { program, args } => match response.exit_code {
            Some(1) if std::path::Path::new(program)
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("rustc")) =>
            {
                let output = String::from_utf8_lossy(&response.raw_output);
                if output.lines().any(|line| line.starts_with("error[E0514]:")) {
                    Some(RUST_COMPILER_MISMATCH)
                } else if output.lines().any(|line| line.starts_with("error[E0463]:"))
                    && args.iter().any(|arg| arg.starts_with("--extern") || arg.starts_with('@'))
                {
                    Some(RUST_CRATE_NOT_FOUND)
                } else {
                    None
                }
            }
            Some(128) if args.iter().any(|arg| arg.starts_with("-L")) => {
                let argv = invocation.direct_argv().unwrap_or_default();
                let log = codex_shell_command::is_dangerous_command::find_git_subcommand(
                    &argv, &["log"],
                );
                log.and_then(|_| {
                    String::from_utf8_lossy(&response.raw_output)
                        .lines()
                        .find_map(git_line_history_advisory)
                })
            }
            _ => None,
        },
        CommandInvocation::Script(_) | CommandInvocation::PowerShellScript(_) => {
            powershell_script_failure_advisory(
                response.exit_code,
                invocation.is_powershell_script(),
                &String::from_utf8_lossy(&response.raw_output),
            )
        }
    };
    let Some(advisory) = advisory else { return };
    if advisory == RUST_COMPILER_MISMATCH
        && let CommandInvocation::Argv { args, .. } = invocation
        && !args.first().is_some_and(|arg| arg.starts_with('+'))
        && let Some((channel, file)) = producer_toolchain(&String::from_utf8_lossy(&response.raw_output))
    {
        super::super::append_notice(&mut response.repair_notice, "\n\n", format!(
            "Rust compiler mismatch: {} builds these crates with `{channel}`. Run `rustc +{channel}` with the same arguments; do not clean shared artifacts.",
            file.display(),
        ));
        return;
    }
    super::super::append_notice(&mut response.repair_notice, "\n\n", advisory);
}

const LINES_COUNT_AT_COMMIT: &str = concat!(
    "git log -L counts lines at the starting commit, and this range ends after its last line. ",
    "Numbers of the working tree are mapped only without a revision and with every -L as start,end:path.",
);
const LINES_START_AT_ONE: &str = "git log -L counts lines from 1. Repeat the check with a start of 1 or more.";
const PATH_ABSENT_AT_COMMIT: &str = "This path does not exist at the starting commit (default HEAD). Find moved or split code with git grep -n -F -e <symbol> HEAD. For a deleted file, project_history with files names the commit.";
const PATTERN_MATCHED_AT_COMMIT: &str = "The pattern is matched at the starting commit (default HEAD), not against local edits. Find the lines with git grep -n -F -e <literal> HEAD -- <path> and use their numbers.";
const PATTERN_SEARCHED_BELOW_START: &str = "git searched only from the line in the error, so an earlier match does not count. A start pattern continues after the previous -L range of the same file: write ^/regex/ or ^:funcname to search from line 1. An end pattern must match below its start and takes no ^.";
const NUMERIC_RANGE: &str = "Pass numbers as one argument after -L: start,end:path, counted at the starting commit (default HEAD); $ and /regex/+offset do not work there.";

fn git_line_history_advisory(line: &str) -> Option<&'static str> {
    let reason = line.strip_prefix("fatal: ")?;
    if reason.starts_with("file ") && reason.contains(" has only ") {
        Some(
            LINES_COUNT_AT_COMMIT,
        )
    } else if reason.starts_with("There is no path ") && reason.ends_with(" in the commit") {
        Some(
            PATH_ABSENT_AT_COMMIT,
        )
    } else if let Some(search_start) = unmatched_pattern_search_start(reason) {
        Some(if search_start > 1 {
            PATTERN_SEARCHED_BELOW_START
        } else {
            PATTERN_MATCHED_AT_COMMIT
        })
    } else if reason.starts_with("-L invalid line number: ") {
        Some(LINES_START_AT_ONE)
    } else if reason.starts_with("-L argument not 'start,end:file' or ':funcname:file':") {
        Some(
            NUMERIC_RANGE,
        )
    } else {
        None
    }
}

/// More history than this is fetched with the tool that reads it.
const SHOWN_HISTORY_BYTES: usize = 6 * 1024;
const HISTORY_INSTEAD: &str = "KD4 read the history of these lines itself. It counts them in the working tree and follows moved text:";

/// The line ranges that the call named by numbers, as `-L start,end:path`.
fn numbered_ranges(args: &[String]) -> Vec<codex_git_utils::HistoryRange> {
    let values = args.iter().enumerate().filter_map(|(index, arg)| {
        let value = arg.strip_prefix("-L")?;
        if value.is_empty() { args.get(index + 1).map(String::as_str) } else { Some(value) }
    });
    values.filter_map(|value| {
        let (lines, path) = value.split_once(':')?;
        let (start, end) = lines.split_once(',')?;
        let start = start.parse::<usize>().ok()?;
        let end = match end.strip_prefix('+') {
            Some(count) => start.checked_add(count.parse::<usize>().ok()?.checked_sub(1)?)?,
            None => end.parse().ok()?,
        };
        Some(codex_git_utils::HistoryRange { path: path.to_owned(), start, end })
    }).collect()
}

/// Answers a `git log -L` that Git refused for its path or its line numbers.
pub(super) async fn attach_line_history(
    response: &mut ExecCommandToolOutput,
    invocation: &CommandInvocation,
    cwd: &std::path::Path,
) {
    let CommandInvocation::Argv { args, .. } = invocation else { return };
    if response.process_id.is_some() || response.exit_code != Some(128)
        || !response.repair_notice.as_deref().is_some_and(|notice|
            notice.contains(LINES_COUNT_AT_COMMIT) || notice.contains(PATH_ABSENT_AT_COMMIT))
    {
        return;
    }
    let ranges = numbered_ranges(args);
    if ranges.is_empty() {
        return;
    }
    let request = codex_git_utils::LineHistoryRequest {
        ranges, commits: Vec::new(), max_patch_bytes: SHOWN_HISTORY_BYTES / 2,
    };
    let history = codex_git_utils::line_history(cwd.to_path_buf(), request);
    let Ok(Ok(history)) = tokio::time::timeout(std::time::Duration::from_secs(5), history).await else { return };
    if let Ok(text) = serde_json::to_string(&history)
        && text.len() <= SHOWN_HISTORY_BYTES
    {
        super::super::append_notice(&mut response.repair_notice, "\n\n", format!("{HISTORY_INSTEAD}\n{text}"));
    }
}

/// The toolchain file of the workspace that built the crates which rustc names in the error.
fn producer_toolchain(output: &str) -> Option<(String, std::path::PathBuf)> {
    let (_, artifact) = output.lines().find(|line| line.contains(" compiled by rustc "))?.split_once("): ")?;
    std::path::Path::new(artifact.trim()).ancestors().find_map(|folder| {
        ["rust-toolchain.toml", "rust-toolchain"].into_iter().find_map(|name| {
            let file = folder.join(name);
            let text = std::fs::read_to_string(&file).ok()?;
            let channel = text.lines().find_map(|line| line.trim().strip_prefix("channel")?.trim().strip_prefix('='))
                .map_or_else(|| text.trim().to_owned(), |value| value.trim().trim_matches('"').to_owned());
            (!channel.is_empty() && !channel.contains(char::is_whitespace)).then_some((channel, file))
        })
    })
}

/// The line where git began a pattern search that found nothing. The pattern itself is quoted
/// before it, so the line is read from the end.
fn unmatched_pattern_search_start(reason: &str) -> Option<u64> {
    let (_, search) = reason
        .strip_prefix("-L parameter ")?
        .rsplit_once(" starting at line ")?;
    let (line, result) = search.split_once(": ")?;
    // A regex reports "No match" and a function name "no match".
    if !result.eq_ignore_ascii_case("no match") {
        return None;
    }
    line.parse().ok()
}
