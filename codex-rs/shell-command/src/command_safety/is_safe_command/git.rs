//! Owns which Git arguments are safe.

use crate::git::GlobalOption;

pub(crate) fn is_safe_git_command(command: &[String]) -> bool {
    command
        .split_first()
        .is_some_and(|(_, args)| safe_git_args(args))
}

pub(super) fn safe_git_args(args: &[String]) -> bool {
    let mut global = GitSafetyOptions::default();
    let Some((subcommand_idx, subcommand)) =
        crate::git::subcommand(args, |_, option| global.accept(option))
    else {
        return false;
    };
    if !global.no_pager {
        return false;
    }

    let subcommand_args = &args[subcommand_idx + 1..];

    match subcommand {
        // log/show can invoke configured signature verifiers through defaults,
        // pretty formats, and abbreviated flags. They require normal approval.
        "diff" => {
            global.fsmonitor_disabled
                && global.auto_refresh_disabled
                && git_diff_disables_helpers(subcommand_args)
        }
        "branch" => git_branch_is_read_only(subcommand_args),
        "status" => global.no_optional_locks && global.fsmonitor_disabled,
        _ => false,
    }
}

#[derive(Default)]
struct GitSafetyOptions {
    no_optional_locks: bool,
    no_pager: bool,
    fsmonitor_disabled: bool,
    auto_refresh_disabled: bool,
}

impl GitSafetyOptions {
    fn accept(&mut self, option: GlobalOption<'_>) -> bool {
        match option {
            GlobalOption::NoOptionalLocks => self.no_optional_locks = true,
            GlobalOption::NoPager => self.no_pager = true,
            GlobalOption::Config("core.fsmonitor=false") => self.fsmonitor_disabled = true,
            GlobalOption::Config("diff.autoRefreshIndex=false") => self.auto_refresh_disabled = true,
            _ => return false,
        }
        true
    }
}

fn git_diff_disables_helpers(args: &[String]) -> bool {
    let (mut no_ext_diff, mut no_textconv) = (false, false);
    for arg in args.iter().map(String::as_str) {
        match arg {
            "--" => break,
            "--no-ext-diff" => no_ext_diff = true,
            "--no-textconv" => no_textconv = true,
            "--cached" | "--staged" | "--stat" | "--name-only" | "--name-status"
            | "--patch" | "-p" | "--numstat" | "--shortstat" | "--summary" => {}
            arg if !arg.starts_with('-') => {}
            // The arity of other options is unproven. In particular a
            // disabling flag could be the value of the preceding option.
            _ => return false,
        }
    }
    no_ext_diff && no_textconv
}

// Treat `git branch` as safe only when the arguments clearly indicate
// a read-only query, not a branch mutation (create/rename/delete).
fn git_branch_is_read_only(branch_args: &[String]) -> bool {
    if branch_args.is_empty() {
        // `git branch` with no additional args lists branches.
        return true;
    }

    let mut saw_read_only_flag = false;
    for arg in branch_args.iter().map(String::as_str) {
        match arg {
            "--list" | "-l" | "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-v"
            | "-vv" | "--verbose" => {
                saw_read_only_flag = true;
            }
            _ if arg.starts_with("--format=") => {
                saw_read_only_flag = true;
            }
            _ => {
                // Any other flag or positional argument may create, rename, or delete branches.
                return false;
            }
        }
    }

    saw_read_only_flag
}
