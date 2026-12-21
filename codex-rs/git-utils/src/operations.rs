//! Resolve repositories, harden Git arguments and handle command-specific retries.
//! The process module owns the deadline, capture limits and child cleanup.

mod process;

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use crate::DISABLED_HOOKS_PATH;
use crate::GitToolingError;
use crate::historical::git_diagnostic;
use crate::historical::strip_git_line_ending;
use crate::info::get_git_repo_root;
use crate::info::is_dubious_ownership_stderr;

pub(crate) use process::DEFAULT_GIT_OUTPUT_LIMIT;
pub(crate) use process::GIT_COMMAND_TIMEOUT;
pub(crate) use process::GitCommandControl;
pub(crate) use process::check_git_output_limits;
pub(crate) use process::git_output_limit_error;
pub(crate) use process::read_git_output;
pub(crate) use process::run_git_output;
pub(crate) use process::run_git_output_with_input;

/// Caller-selected working directories must not inherit repository routing.
/// Explicit index overrides are applied only after these names are removed.
const GIT_ROUTING_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

pub(crate) fn configure_git_command(command: &mut Command, cwd: &Path) {
    command.current_dir(cwd);
    for &name in GIT_ROUTING_ENV {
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

pub(crate) fn ensure_git_repository_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<(), GitToolingError> {
    match run_git_for_stdout_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--is-inside-work-tree"),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(output) if output.trim() == "true" => Ok(()),
        Ok(_) => Err(GitToolingError::NotAGitRepository {
            path: path.to_path_buf(),
        }),
        Err(GitToolingError::GitCommand { status, .. }) if status.code() == Some(128) => {
            Err(GitToolingError::NotAGitRepository {
                path: path.to_path_buf(),
            })
        }
        Err(err) => Err(err),
    }
}

/// Resolves `HEAD`, returning `Ok(None)` only when it does not resolve yet
/// (an unborn branch).
///
/// A quiet revision lookup can also fail on a broken ref, so confirm an
/// actual missing branch before treating it as unborn.
pub(crate) fn resolve_head(path: &Path) -> Result<Option<String>, GitToolingError> {
    resolve_head_with_control(path, &GitCommandControl::new())
}

/// Controlled variant retains the same distinction between unborn HEAD and fatal Git errors.
pub(crate) fn resolve_head_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<Option<String>, GitToolingError> {
    match run_git_for_stdout_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from("HEAD"),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(sha) => Ok(Some(sha)),
        Err(error)
            if matches!(&error, GitToolingError::GitCommand { status, stderr, .. }
                if status.code() == Some(1) && stderr.is_empty()) =>
        {
            let reference = run_git_for_stdout_with_control(
                path, ["symbolic-ref", "--quiet", "HEAD"], None, control,
            )?;
            if !reference.starts_with("refs/heads/") {
                return Err(error);
            }
            match run_git_for_stdout_with_control(
                path, ["show-ref", "--verify", "--quiet", &reference], None, control,
            ) {
                Err(GitToolingError::GitCommand { status, stderr, .. })
                    if status.code() == Some(1) && stderr.is_empty() => Ok(None),
                Ok(_) => Err(error),
                Err(other) => Err(other),
            }
        }
        Err(other) => Err(other),
    }
}

pub(crate) fn resolve_repository_root(path: &Path) -> Result<PathBuf, GitToolingError> {
    resolve_repository_root_with_control(path, &GitCommandControl::new())
}

pub(crate) fn resolve_repository_root_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<PathBuf, GitToolingError> {
    let root = run_git_for_stdout_exact_limited_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--show-toplevel"),
        ],
        /*env*/ None,
        DEFAULT_GIT_OUTPUT_LIMIT,
        control,
    )?;
    Ok(PathBuf::from(strip_git_line_ending(&root)))
}

pub(crate) fn run_git_for_stdout<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact(dir, args, env).map(|value| value.trim().to_string())
}

pub(crate) fn run_git_for_stdout_with_control<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    control: &GitCommandControl,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited_with_control(dir, args, env, DEFAULT_GIT_OUTPUT_LIMIT, control)
        .map(|value| value.trim().to_string())
}

/// Source bytes and NUL-delimited path inventories must not be whitespace-trimmed.
pub(crate) fn run_git_for_stdout_exact<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited(dir, args, env, DEFAULT_GIT_OUTPUT_LIMIT)
}

pub(crate) fn run_git_for_stdout_exact_limited<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited_with_control(
        dir,
        args,
        env,
        stdout_limit,
        &GitCommandControl::new(),
    )
}

fn run_git_for_stdout_exact_limited_with_control<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    control.check()?;
    let run = run_git(
        crate::git_executable(),
        dir,
        collect_git_args(args),
        env,
        stdout_limit,
        control,
    )?;
    let stdout = String::from_utf8(run.output.stdout).map_err(|source| {
        GitToolingError::GitOutputUtf8 {
            command: build_command_string(&run.command),
            source,
        }
    })?;
    control.check()?;
    Ok(stdout)
}

fn collect_git_args<I, S>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter()
        .map(|arg| OsString::from(arg.as_ref()))
        .collect()
}

fn run_git(
    git: &Path,
    dir: &Path,
    args: Vec<OsString>,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<GitRun, GitToolingError> {
    let args_vec = git_args_with_hardening(&args, None);
    let output = run_git_attempt(git, dir, &args_vec, env, stdout_limit, control)?;
    if output.status.success() {
        return Ok(GitRun {
            command: args_vec,
            output,
        });
    }

    let mut command_args = args_vec;
    let mut status = output.status;
    let mut stderr = output.stderr;
    if is_dubious_ownership_stderr(status.success(), &stderr)
        && let Some(repo_root) = get_git_repo_root(dir)
    {
        let retry_args = git_args_with_hardening(&args, Some(repo_root.as_path()));
        let retry_output = run_git_attempt(git, dir, &retry_args, env, stdout_limit, control)?;
        if retry_output.status.success() {
            return Ok(GitRun {
                command: retry_args,
                output: retry_output,
            });
        }
        command_args = retry_args;
        status = retry_output.status;
        stderr = retry_output.stderr;
    }

    Err(GitToolingError::GitCommand {
        command: build_command_string(&command_args),
        status,
        stderr: git_diagnostic(&stderr),
    })
}

fn git_args_with_hardening(args: &[OsString], safe_directory: Option<&Path>) -> Vec<OsString> {
    let mut args_vec = Vec::with_capacity(args.len() + 4);
    // Keep internal Git helper commands independent of configured hook directories.
    args_vec.push(OsString::from("-c"));
    args_vec.push(OsString::from(format!(
        "core.hooksPath={DISABLED_HOOKS_PATH}"
    )));
    if let Some(safe_directory) = safe_directory {
        args_vec.push(OsString::from("-c"));
        args_vec.push(OsString::from(format!(
            "safe.directory={}",
            safe_directory.to_string_lossy()
        )));
    }
    args_vec.extend(args.iter().cloned());
    args_vec
}

fn run_git_attempt(
    git: &Path,
    dir: &Path,
    args: &[OsString],
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, GitToolingError> {
    let mut command = Command::new(git);
    configure_git_command(&mut command, dir);
    if let Some(envs) = env {
        for (key, value) in envs {
            command.env(key, value);
        }
    }
    command.args(args);
    Ok(run_git_output(command, stdout_limit, control)?)
}

fn build_command_string(args: &[OsString]) -> String {
    if args.is_empty() {
        return "git".to_string();
    }
    let joined = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    format!("git {joined}")
}

struct GitRun {
    command: Vec<OsString>,
    output: std::process::Output,
}
