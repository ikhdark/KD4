//! Bounded Git inspection commands shared by metadata and remote diff collection.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_supervised;

use super::GIT_COMMAND_TIMEOUT;
use super::get_git_repo_root;
use crate::DISABLED_HOOKS_PATH;

/// Run a git command with a timeout to prevent blocking on large repositories
pub(super) async fn run_git_command_with_timeout(args: &[&str], cwd: &Path) -> Option<std::process::Output> {
    // These callers only inspect repository metadata. Worktree workflows probe
    // once and pass their override directly to the lower-level runner.
    run_git_command_with_timeout_from(
        crate::git_executable_async().await,
        args,
        cwd,
        crate::FsmonitorOverride::Disabled,
    )
    .await
}

struct LocalFsmonitorProbeRunner<'a> {
    git: &'a Path,
    cwd: &'a Path,
}

impl crate::FsmonitorProbeRunner for LocalFsmonitorProbeRunner<'_> {
    async fn run_probe(&mut self, args: &[&str]) -> Option<Vec<u8>> {
        // Both probes are fast, bounded metadata queries that do not inspect the
        // worktree or index, so do not reduce the requested command's timeout.
        // Keep the raw configuration query intact while containing any helper
        // processes started by the selected Git executable or wrapper.
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let output = run_git_command_attempt(
            self.git,
            &args,
            self.cwd,
            crate::FsmonitorOverride::Disabled,
            crate::operations::DEFAULT_GIT_OUTPUT_LIMIT,
        )
        .await?;
        output.status.success().then_some(output.stdout)
    }
}

pub(super) async fn detect_local_fsmonitor_override(git: &Path, cwd: &Path) -> crate::FsmonitorOverride {
    let mut runner = LocalFsmonitorProbeRunner { git, cwd };
    crate::detect_fsmonitor_override(&mut runner).await
}

async fn run_git_command_with_timeout_from(
    git: &Path,
    args: &[&str],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
) -> Option<std::process::Output> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    run_git_command_with_timeout_os_from(git, &args, cwd, fsmonitor).await
}

async fn run_git_command_with_timeout_os_from(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
) -> Option<std::process::Output> {
    run_git_command_with_options(
        git,
        args,
        cwd,
        fsmonitor,
        crate::operations::DEFAULT_GIT_OUTPUT_LIMIT,
        GitInspectionOptions::default(),
    )
    .await
}

#[derive(Clone, Copy, Default)]
pub(super) struct GitInspectionOptions<'a> {
    pub(super) index: Option<&'a Path>,
    pub(super) object_directory: Option<&'a Path>,
    pub(super) config: &'a [(OsString, &'static str)],
    pub(super) safe_directory: Option<&'a Path>,
    pub(super) stdout_budget: Option<&'a AtomicUsize>,
    pub(super) capture_limit_hit: Option<&'a AtomicBool>,
}

pub(super) async fn run_git_command_with_options(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    options: GitInspectionOptions<'_>,
) -> Option<std::process::Output> {
    let command_args = git_inspection_args_os(args, fsmonitor, options.safe_directory);
    let mut reservation = GitOutputReservation::new(options.stdout_budget);
    let mut output = run_git_command_attempt_with_options(
        git, &command_args, cwd, fsmonitor, stdout_limit, options, &mut reservation,
    )
    .await?;
    if options.safe_directory.is_none()
        && let Some(retry_args) = safe_directory_retry_args_os(
            args,
            cwd,
            fsmonitor,
            output.status.success(),
            &output.stderr,
        )
    {
        drop(output);
        reservation.release();
        output = run_git_command_attempt_with_options(
            git, &retry_args, cwd, fsmonitor, stdout_limit, options, &mut reservation,
        )
        .await?;
    }
    reservation.commit();
    Some(output)
}

// Hold aggregate stdout capacity while bytes are captured. An abandoned
// attempt returns its reservation; a returned result is counted until the
// operation drops the shared counter.
struct GitOutputReservation<'a> {
    remaining: Option<&'a AtomicUsize>,
    covered: usize,
}

impl<'a> GitOutputReservation<'a> {
    fn new(remaining: Option<&'a AtomicUsize>) -> Self {
        Self {
            remaining,
            covered: 0,
        }
    }

    /// False when the shared budget has no room for `total` bytes.
    fn cover_size(&mut self, total: usize) -> bool {
        let extra = total.saturating_sub(self.covered);
        if extra != 0 {
            if let Some(remaining) = self.remaining {
                let reserved = remaining.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(extra)
                });
                if reserved.is_err() {
                    return false;
                }
            }
            self.covered = total;
        }
        true
    }

    fn release(&mut self) {
        let covered = std::mem::take(&mut self.covered);
        if let Some(remaining) = self.remaining {
            remaining.fetch_add(covered, Ordering::Relaxed);
        }
    }

    fn commit(&mut self) {
        self.covered = 0;
    }
}

impl Drop for GitOutputReservation<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn safe_directory_retry_args_os(
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    status_success: bool,
    stderr: &[u8],
) -> Option<Vec<OsString>> {
    if !is_passive_git_inspection_os(args) || !is_dubious_ownership_stderr(status_success, stderr) {
        return None;
    }
    let repo_root = get_git_repo_root(cwd)?;
    Some(git_inspection_args_os(
        args,
        fsmonitor,
        Some(repo_root.as_path()),
    ))
}

fn is_passive_git_inspection_os(args: &[OsString]) -> bool {
    // `--literal-pathspecs` only changes how paths match; classify the command after it.
    let args = match args {
        [option, rest @ ..] if option == "--literal-pathspecs" => rest,
        _ => args,
    };
    let Some(command) = args.first().and_then(|arg| arg.to_str()) else {
        return false;
    };
    if command == "remote" {
        return matches!(args, [_])
            || matches!(args, [_, option] if option == "-v")
            || matches!(args, [_, subcommand, _] if subcommand == "get-url");
    }
    matches!(
        command,
        "branch"
            | "diff"
            | "for-each-ref"
            | "log"
            | "ls-files"
            | "merge-base"
            | "rev-list"
            | "rev-parse"
            | "status"
            | "symbolic-ref"
    )
}

fn git_inspection_args_os(
    args: &[OsString],
    fsmonitor: crate::FsmonitorOverride,
    safe_directory: Option<&Path>,
) -> Vec<OsString> {
    let mut command_args = vec![
        OsString::from("-c"),
        OsString::from(format!("core.hooksPath={DISABLED_HOOKS_PATH}")),
        OsString::from("-c"),
        OsString::from(fsmonitor.git_config_arg()),
        OsString::from("-c"),
        OsString::from("core.quotePath=true"),
    ];
    if let Some(safe_directory) = safe_directory {
        command_args.push(OsString::from("-c"));
        let mut safe_directory_arg = OsString::from("safe.directory=");
        safe_directory_arg.push(safe_directory.as_os_str());
        command_args.push(safe_directory_arg);
    }
    command_args.extend(args.iter().cloned());
    command_args
}

pub(crate) fn is_dubious_ownership_stderr(status_success: bool, stderr: &[u8]) -> bool {
    if status_success {
        return false;
    }
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.contains("detected dubious ownership") && stderr.contains("safe.directory")
}

async fn run_git_command_attempt(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
) -> Option<std::process::Output> {
    let mut reservation = GitOutputReservation::new(None);
    run_git_command_attempt_with_options(
        git,
        args,
        cwd,
        fsmonitor,
        stdout_limit,
        GitInspectionOptions::default(),
        &mut reservation,
    )
    .await
}

async fn run_git_command_attempt_with_options(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    options: GitInspectionOptions<'_>,
    reservation: &mut GitOutputReservation<'_>,
) -> Option<std::process::Output> {
    let mut command = Command::new(git);
    crate::operations::configure_git_read(&mut command, cwd, options.index, options.config);
    if let Some(objects) = options.object_directory {
        command.env("GIT_OBJECT_DIRECTORY", objects);
    }
    command.args(args);
    let policy = CapturePolicy {
        stdout_limit: stdout_limit as u64,
        stderr_limit: Some(crate::operations::GIT_STDERR_LIMIT as u64),
        admission: HelperAdmission::Counted,
        console: HelperConsole::Shared,
        // Clean filters and remote helpers end with the command. A completed
        // inspection may intentionally have started Git's built-in fsmonitor daemon.
        descendants: if fsmonitor == crate::FsmonitorOverride::BuiltIn {
            HelperDescendants::OutliveExit(|status| matches!(status.code(), Some(0 | 1)))
        } else {
            HelperDescendants::End
        },
    };
    let result = run_supervised(command, &policy, GIT_COMMAND_TIMEOUT, |stdout| {
        reservation.cover_size(stdout as usize)
    })
    .await;

    match result {
        Ok(output) => Some(output),
        Err(CaptureFailure::LimitExceeded { .. } | CaptureFailure::OutputRefused) => {
            if let Some(limit_hit) = options.capture_limit_hit {
                limit_hit.store(true, Ordering::Relaxed);
            }
            None
        }
        Err(_) => None, // Timeout or error
    }
}
