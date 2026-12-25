//! Isolate Git command environments from inherited repository routing.
//! The process module owns the deadline, capture limits and child cleanup.

mod process;
pub(crate) mod read;

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

pub(crate) use process::DEFAULT_GIT_OUTPUT_LIMIT;
pub(crate) use process::GIT_COMMAND_TIMEOUT;
pub(crate) use process::GitCommandControl;
pub(crate) use process::check_git_output_limits;
pub(crate) use process::git_output_limit_error;
pub(crate) use process::read_git_output;
pub(crate) use process::run_git_output;
pub(crate) use process::run_git_output_with_input;

/// Variables that point Git at another repository or inject configuration.
/// Callers that select a working directory must not inherit them. Explicit
/// index overrides are applied only after these names are removed.
pub const GIT_REPOSITORY_ROUTING_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Variables that change how the paths given to Git are matched.
const GIT_PATHSPEC_ENV: &[&str] = &[
    "GIT_GLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
];

pub(crate) fn configure_git_command(command: &mut Command, cwd: &Path) {
    command.current_dir(cwd);
    for &name in GIT_REPOSITORY_ROUTING_ENV.iter().chain(GIT_PATHSPEC_ENV) {
        command.env_remove(name);
    }
}

// Numbered keys preserve filter driver names containing '='. Start the
// frame from zero after removing inherited configuration and index routing.
pub(crate) fn configure_git_read<K: AsRef<OsStr>>(
    command: &mut Command,
    cwd: &Path,
    index: Option<&Path>,
    config: &[(K, &str)],
) {
    configure_git_command(command, cwd);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    if !config.is_empty() {
        for (slot, (key, value)) in config.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{slot}"), key)
                .env(format!("GIT_CONFIG_VALUE_{slot}"), value);
        }
        command.env("GIT_CONFIG_COUNT", config.len().to_string());
    }
}
