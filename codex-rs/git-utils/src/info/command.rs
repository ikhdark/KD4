//! Bounded Git inspection commands shared by metadata and remote diff collection.

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use tokio::process::Command;
use tokio::time::Duration as TokioDuration;
use tokio::time::timeout;

use super::GIT_COMMAND_TIMEOUT;
use super::get_git_repo_root;
use crate::DISABLED_HOOKS_PATH;
use crate::historical::GIT_ROUTING_ENV;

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

    fn cover_size(&mut self, total: usize) -> std::io::Result<()> {
        let extra = total.saturating_sub(self.covered);
        if extra != 0 {
            if let Some(remaining) = self.remaining {
                remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                        left.checked_sub(extra)
                    })
                    .map_err(|_| git_output_limit_error())?;
            }
            self.covered = total;
        }
        Ok(())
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

fn git_output_limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "Git output exceeds the supported capture limit",
    )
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
    for &name in GIT_ROUTING_ENV {
        command.env_remove(name);
    }
    if let Some(index) = options.index {
        command.env("GIT_INDEX_FILE", index);
    }
    if let Some(objects) = options.object_directory {
        command.env("GIT_OBJECT_DIRECTORY", objects);
    }
    if !options.config.is_empty() {
        // Unlike -c key=value, the numbered environment keys preserve a
        // driver name containing '='.
        for (slot, (key, value)) in options.config.iter().enumerate() {
            command.env(format!("GIT_CONFIG_KEY_{slot}"), key);
            command.env(format!("GIT_CONFIG_VALUE_{slot}"), value);
        }
        command.env("GIT_CONFIG_COUNT", options.config.len().to_string());
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = timeout(
        GIT_COMMAND_TIMEOUT,
        run_git_child(command, fsmonitor, stdout_limit, reservation),
    )
    .await;

    match result {
        Ok(Ok(output)) => Some(output),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            if let Some(limit_hit) = options.capture_limit_hit {
                limit_hit.store(true, Ordering::Relaxed);
            }
            None
        }
        _ => None, // Timeout or error
    }
}

#[cfg(windows)]
struct GitInspectionRoot {
    owned: Option<(codex_utils_pty::ManagedRootProcess, tokio::process::Child)>,
    attached: bool,
    runtime: tokio::runtime::Handle,
}

#[cfg(windows)]
impl Drop for GitInspectionRoot {
    fn drop(&mut self) {
        let Some((managed, child)) = self.owned.take() else {
            return;
        };
        // A cancelled observer may drop the guard outside the launch runtime.
        // Both helpers transfer child and admission before returning the wait
        // future. Dropping that future never aborts retained cleanup.
        let _runtime = self.runtime.enter();
        if self.attached {
            drop(managed.terminate_and_reap(child));
        } else {
            drop(managed.cleanup_after_failed_attach(child));
        }
    }
}

/// Runs the prepared Git child inside a Windows Job so descendants such as
/// clean filters and remote helpers end with the command on timeout or
/// cancellation.
#[cfg(windows)]
async fn run_git_child(
    mut command: Command,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    reservation: &mut GitOutputReservation<'_>,
) -> std::io::Result<std::process::Output> {
    command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
    let managed = codex_utils_pty::ManagedRootProcess::reserve_with_reclaim().await?;
    let runtime = tokio::runtime::Handle::current();
    let (caller_closed, setup_interest) = tokio::sync::oneshot::channel::<()>();
    // Keep the entire native setup under one blocking owner. A timed-out
    // caller cannot abandon an already-started root without retained cleanup.
    let (mut root, stdout, stderr) = tokio::task::spawn_blocking(move || {
        managed.require_descendant_containment()?;
        // Windows child-pipe reads use Tokio's non-cancellable blocking pool.
        // Anonymous temporary files have no pipe writers to await on shutdown.
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        command
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let check_interest = || {
            if caller_closed.is_closed() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Git process setup was cancelled",
                ))
            } else {
                Ok(())
            }
        };
        check_interest()?;
        let child = command.spawn()?;
        let pid = child.id();
        let mut root = GitInspectionRoot {
            owned: Some((managed, child)),
            attached: false,
            runtime,
        };
        check_interest()?;
        let pid = pid.ok_or_else(|| std::io::Error::other("missing Git process id"))?;
        let (managed, _) = root.owned.as_ref().ok_or_else(|| std::io::Error::other("Git root no longer owned"))?;
        managed.attach_and_resume(pid)?;
        root.attached = true;
        Ok::<_, std::io::Error>((root, stdout, stderr))
    })
    .await
    .map_err(std::io::Error::other)??;
    drop(setup_interest);

    let (managed, child) = root.owned.as_mut().ok_or_else(|| std::io::Error::other("Git root no longer owned"))?;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            _ = tokio::time::sleep(TokioDuration::from_millis(10)) => {
                crate::operations::check_git_output_limits(&stdout, &stderr, stdout_limit)?;
                if reservation.remaining.is_some() {
                    reservation.cover_size(stdout.metadata()?.len() as usize)?;
                }
            }
        }
    };
    let stdout_limit = if reservation.remaining.is_some() {
        crate::operations::check_git_output_limits(&stdout, &stderr, stdout_limit)?;
        let captured = stdout.metadata()?.len();
        if captured > stdout_limit as u64 {
            return Err(git_output_limit_error());
        }
        reservation.cover_size(captured as usize)?;
        reservation.covered
    } else {
        stdout_limit
    };
    let output = tokio::task::spawn_blocking(move || {
        crate::operations::read_git_output(stdout, stderr, status, stdout_limit)
    })
    .await
    .map_err(std::io::Error::other)??;
    if fsmonitor == crate::FsmonitorOverride::BuiltIn
        && output
            .status
            .code()
            .is_some_and(|code| code == 0 || code == 1)
    {
        // A completed inspection may intentionally have started Git's
        // built-in fsmonitor daemon. Timeout and cancellation never reach
        // this transfer of ownership.
        managed.preserve_descendants()?;
    }
    // A successful collection already reaped the root. Ordinary Job close
    // still ends descendants unless the completed inspection preserved them.
    drop(root.owned.take());
    Ok(output)
}
