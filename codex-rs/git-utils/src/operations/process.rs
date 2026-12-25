//! Owns the limits, the deadline and the error texts of bounded synchronous Git commands.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;

pub(crate) const DEFAULT_GIT_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
const GIT_STDERR_LIMIT: usize = 1024 * 1024;
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// One deadline/cancellation owner across the subprocesses of a Git operation.
#[derive(Clone)]
pub(crate) struct GitCommandControl {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl GitCommandControl {
    pub(crate) fn new() -> Self {
        Self {
            deadline: Instant::now() + GIT_COMMAND_TIMEOUT,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(git_cancelled_error());
        }
        if Instant::now() >= self.deadline {
            return Err(git_timeout_error());
        }
        Ok(())
    }
}

fn git_cancelled_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "Git operation cancelled; working files may be partially changed; inspect before retrying",
    )
}

fn git_timeout_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "Git operation exceeded 30 seconds; working files may be partially changed; inspect before retrying",
    )
}

pub(crate) fn git_output_limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "Git output exceeds the supported capture limit",
    )
}

pub(crate) fn check_git_output_limits(
    stdout: &std::fs::File,
    stderr: &std::fs::File,
    stdout_limit: usize,
) -> std::io::Result<()> {
    if stdout.metadata()?.len() > stdout_limit as u64
        || stderr.metadata()?.len() > GIT_STDERR_LIMIT as u64
    {
        return Err(git_output_limit_error());
    }
    Ok(())
}

pub(crate) fn read_git_output(
    mut stdout: std::fs::File,
    mut stderr: std::fs::File,
    status: std::process::ExitStatus,
    stdout_limit: usize,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::io::Seek;
    check_git_output_limits(&stdout, &stderr, stdout_limit)?;
    stdout.rewind()?;
    stderr.rewind()?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    // Recheck actual bytes too: an inherited writer can grow a file after stat.
    stdout.take(stdout_limit as u64 + 1).read_to_end(&mut stdout_bytes)?;
    stderr.take(GIT_STDERR_LIMIT as u64 + 1).read_to_end(&mut stderr_bytes)?;
    if stdout_bytes.len() > stdout_limit || stderr_bytes.len() > GIT_STDERR_LIMIT {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
            "Git output grew beyond the supported capture limit"));
    }
    Ok(std::process::Output { status, stdout: stdout_bytes, stderr: stderr_bytes })
}

/// Run a Git command that reads no input.
pub(crate) fn run_git_output(
    command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> std::io::Result<std::process::Output> {
    run_git_output_with_input(command, stdout_limit, control, None)
}

/// Filters and helpers that Git starts end with the command.
pub(crate) fn run_git_output_with_input(
    mut command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    let policy = CapturePolicy {
        stdout_limit: stdout_limit as u64,
        stderr_limit: Some(GIT_STDERR_LIMIT as u64),
        admission: HelperAdmission::Counted,
        console: HelperConsole::Shared,
        descendants: HelperDescendants::End,
    };
    let run = BlockingRun {
        input,
        deadline: Some(control.deadline),
        timeout: None,
        cancelled: Some(&control.cancelled),
    };
    let output = run_blocking(&mut command, &policy, run).map_err(|failure| match failure {
        CaptureFailure::Cancelled => git_cancelled_error(),
        CaptureFailure::TimedOut { .. } => git_timeout_error(),
        CaptureFailure::LimitExceeded { .. } => git_output_limit_error(),
        failure => failure.into(),
    })?;
    control.check()?;
    Ok(output)
}
