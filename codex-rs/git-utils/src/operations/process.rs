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
pub(crate) const GIT_STDERR_LIMIT: usize = 1024 * 1024;
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

const OPERATION_CANCELLED: &str = "Git operation cancelled; working files may be partially changed; inspect before retrying";
const OPERATION_TIMED_OUT: &str = "Git operation exceeded 30 seconds; working files may be partially changed; inspect before retrying";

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

    /// The same operation, ended `margin` earlier; cancellation stays shared.
    pub(crate) fn ending_before(&self, margin: Duration) -> Self {
        Self {
            deadline: self.deadline.checked_sub(margin).unwrap_or(self.deadline),
            cancelled: Arc::clone(&self.cancelled),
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
        OPERATION_CANCELLED,
    )
}

fn git_timeout_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        OPERATION_TIMED_OUT,
    )
}

fn git_output_limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "Git output exceeds the supported capture limit",
    )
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
