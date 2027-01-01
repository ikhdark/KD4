//! Owns which Git commands only read the repository.

use codex_shell_command::git::GlobalOption;
use codex_shell_command::git;

use super::command_basename;
use super::contains_shell_syntax;
use super::normalized_command_tokens;
use super::unwrap_command_tokens;

pub fn command_reads_repository_history(command: &[String]) -> bool {
    if contains_shell_syntax(command) {
        return false;
    }
    let normalized = normalized_command_tokens(command);
    let unwrapped = unwrap_command_tokens(&normalized);
    matches!(git_subcommand(unwrapped), Some("log" | "show" | "shortlog"))
        && !unwrapped
            .iter()
            .any(|token| matches!(token.as_str(), "-g" | "--walk-reflogs" | "--reflog"))
}

pub(super) fn git_subcommand(tokens: &[String]) -> Option<&str> {
    if command_basename(tokens.first()?) != "git" {
        return None;
    }
    // Retain the mutation classifier's narrower spelling set. In particular
    // it recognizes detached -C, inline --config-env and long --no-pager.
    let (_, subcommand) = git::subcommand(&tokens[1..], |token, option| match option {
        GlobalOption::Config(_) | GlobalOption::NoOptionalLocks => true,
        GlobalOption::ConfigEnv(_) => token != "--config-env",
        GlobalOption::NoPager => token == "--no-pager",
        GlobalOption::Value(name) => {
            token == "-C" || matches!(name, "--git-dir" | "--work-tree" | "--namespace" | "--exec-path")
        }
        GlobalOption::Unknown => matches!(
            token,
            "--paginate"
                | "-p"
                | "--literal-pathspecs"
                | "--no-literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
        ),
    })?;
    Some(subcommand)
}

/// True for a plain `git` invocation whose subcommand only reads repository state.
pub fn command_is_read_only_git(command: &[String]) -> bool {
    if contains_shell_syntax(command) {
        return false;
    }
    git_subcommand(command)
        .is_some_and(|subcommand| git_argv_is_read_only(command, subcommand, false))
}

pub(super) fn git_argv_is_read_only(command: &[String], subcommand: &str, allow_cwd_change: bool) -> bool {
    if !is_read_only_git_subcommand(subcommand) {
        return false;
    }
    // Preserve known presentation-only configuration, not arbitrary executable
    // overrides. Keep exact argv case: -C changes cwd, whereas -c sets config.
    let removable = match command.get(1).map(String::as_str) {
        Some("-ccolor.ui=false" | "-ccore.pager=cat") => 1,
        Some("-c")
            if command
                .get(2)
                .is_some_and(|arg| matches!(arg.as_str(), "color.ui=false" | "core.pager=cat")) =>
        {
            2
        }
        // Changing cwd does not make a read mutate, but its output cannot be
        // attributed to the caller's cwd without resolving that change.
        Some("-C") if allow_cwd_change && command.get(2).is_some() => 2,
        _ => 0,
    };
    if removable > 0 {
        let mut stripped = command.to_vec();
        stripped.drain(1..=removable);
        return git_argv_is_read_only(&stripped, subcommand, allow_cwd_change);
    }
    if matches!(subcommand, "diff" | "log" | "show" | "status") {
        // These commands can write with --output or invoke external programs.
        // Do not override the safety owner's rejection with a subcommand label.
        codex_shell_command::is_safe_command::is_known_safe_direct_argv(command)
    } else {
        // Unknown options can run pagers, upload helpers, or content filters.
        // Preserve ordinary operand-only readers, but do not certify arbitrary
        // global configuration or unsupported subcommand options as read-only.
        command.get(1).is_some_and(|arg| arg == subcommand)
            && command.iter().skip(2).all(|arg| !arg.starts_with('-'))
    }
}

/// Lease sharing, and the commands beside a search. Configured helpers (textconv, signature verifiers, clean
/// filters) stay possible, so refuse just what argv itself asks for: a written
/// file, a named program, or configuration that could supply either.
pub(crate) fn git_argv_only_observes(command: &[String]) -> bool {
    let Some((program, args)) = command.split_first() else {
        return false;
    };
    if !program.eq_ignore_ascii_case("git") && !program.eq_ignore_ascii_case("git.exe") {
        return false;
    }
    let Some((index, subcommand)) = git::subcommand(args, |token, option| {
        matches!(option, GlobalOption::NoPager | GlobalOption::NoOptionalLocks)
            || matches!(token, "-C" | "--literal-pathspecs")
    }) else {
        return false;
    };
    // Every revision reader parses diff options, including --output. Keep
    // checking after `--`: an option value could have consumed the terminator.
    is_read_only_git_subcommand(subcommand)
        && !args[index + 1..].iter().any(|arg| {
            abbreviates_long_option(arg, "output")
                || (subcommand == "grep"
                    && (abbreviates_long_option(arg, "open-files-in-pager")
                        || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('O'))))
        })
}

/// Git accepts any unique prefix of a long option.
fn abbreviates_long_option(arg: &str, option: &str) -> bool {
    arg.strip_prefix("--").is_some_and(|arg| {
        let name = arg.split_once('=').map_or(arg, |(name, _)| name);
        !name.is_empty() && option.starts_with(name)
    })
}

fn is_read_only_git_subcommand(subcommand: &str) -> bool {
    matches!(
        subcommand,
        "blame"
            | "cat-file"
            | "describe"
            | "diff"
            | "for-each-ref"
            | "grep"
            | "log"
            | "ls-files"
            | "ls-tree"
            | "name-rev"
            | "rev-parse"
            | "rev-list"
            | "shortlog"
            | "show"
            | "status"
    )
}
