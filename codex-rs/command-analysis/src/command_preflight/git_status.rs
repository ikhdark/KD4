//! Owns the read-only equivalent of a Git status command.

use codex_shell_command::git::GlobalOption;
use codex_shell_command::git;

use crate::command_shape::CommandInvocation;

pub(super) fn git_status_read_only_equivalent(invocation: &CommandInvocation) -> Option<CommandInvocation> {
    let CommandInvocation::Argv { program, args } = invocation else {
        return None;
    };
    if !git::is_git_program(program) {
        return None;
    }
    let mut locks_disabled = false;
    let mut fsmonitor_disabled = false;
    let (subcommand_index, subcommand) = git::subcommand(args, |_, option| {
        match option {
            GlobalOption::NoOptionalLocks => locks_disabled = true,
            GlobalOption::Config(config) | GlobalOption::ConfigEnv(config) => {
                let (key, value) = config.split_once('=').unwrap_or((config, ""));
                if key.eq_ignore_ascii_case("core.fsmonitor") {
                    fsmonitor_disabled = matches!(option, GlobalOption::Config(_)) && value == "false";
                }
            }
            _ => {}
        }
        true
    })?;
    if subcommand != "status" || (locks_disabled && fsmonitor_disabled) {
        return None;
    }

    let mut repaired_args = Vec::with_capacity(args.len() + 3);
    if !locks_disabled {
        repaired_args.push("--no-optional-locks".to_string());
    }
    // Command-line Git config values apply in order. Place the normalization
    // after the user's globals so an earlier hook setting cannot override it.
    let (global_args, subcommand_and_args) = args.split_at(subcommand_index);
    repaired_args.extend_from_slice(global_args);
    if !fsmonitor_disabled {
        repaired_args.extend(["-c".to_string(), "core.fsmonitor=false".to_string()]);
    }
    repaired_args.extend_from_slice(subcommand_and_args);
    Some(CommandInvocation::Argv {
        program: program.clone(),
        args: repaired_args,
    })
}
