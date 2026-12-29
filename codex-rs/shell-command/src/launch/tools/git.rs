//! Owns what a Git command does.

use super::CommandClass as Class;

pub(super) fn class(args: &[String]) -> Class {
    let Some((index, subcommand)) = crate::git::subcommand(args, |_, _| true) else { return Class::Utility };
    match subcommand {
        _ if checks_whitespace(subcommand, &args[index + 1..]) => Class::Checks,
        "add" | "am" | "apply" | "bisect" | "checkout" | "cherry-pick" | "clean" | "clone" | "commit"
        | "fetch" | "gc" | "lfs" | "merge" | "pull" | "push" | "rebase" | "reset" | "restore"
        | "revert" | "stash" | "submodule" | "switch" | "worktree" => Class::Tooling,
        _ => Class::Utility,
    }
}

/// `--check` as an option of its own, not the value of another option or a path. Between two
/// files outside the index the exit code says that they differ, whatever the check finds.
fn checks_whitespace(subcommand: &str, args: &[String]) -> bool {
    const VALUE_OPTIONS: &[&str] = &[
        "-G", "-I", "-O", "-S", "-U", "-l", "--anchored", "--color-moved-ws",
        "--diff-algorithm", "--diff-filter", "--dst-prefix", "--ignore-matching-lines",
        "--inter-hunk-context", "--line-prefix", "--output", "--rotate-to",
        "--skip-to", "--src-prefix", "--unified", "--word-diff-regex",
    ];
    const APPLY_VALUES: &[&str] = &["-p", "-C", "--directory", "--exclude", "--include", "--whitespace"];
    let values = match subcommand {
        "apply" => APPLY_VALUES,
        "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "show" => VALUE_OPTIONS,
        _ => return false,
    };
    let mut checks = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--check" => checks = true,
            "--no-index" => return false,
            "--" => break,
            _ if values.contains(&arg) => { args.next(); }
            _ => {}
        }
    }
    checks
}
