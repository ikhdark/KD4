//! Owns the limits and error texts of the Git, Node and npm commands that plugins run.
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::time::Duration;
use std::time::Instant;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::CapturedOutput;
use codex_utils_pty::captured_command::CapturedStream;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;

const COMMAND_MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

const COMMAND_POLICY: CapturePolicy = CapturePolicy {
    stdout_limit: COMMAND_MAX_OUTPUT_BYTES,
    stderr_limit: Some(COMMAND_MAX_OUTPUT_BYTES),
    admission: HelperAdmission::Counted,
    console: HelperConsole::Hidden,
    // Successful commands may intentionally leave a Git daemon running.
    descendants: HelperDescendants::OutliveExit(|status| status.success()),
};

/// For Git commands that stay local or only ask a server for its refs.
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// For Git commands that download objects. Git itself stops an HTTP transfer that
/// stalls (see [`git_transfer_command`]), so this only bounds one that never ends.
pub(crate) const GIT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);

/// A Git command that gives up after 30 seconds below 1 kB/s, not after a total time.
pub(crate) fn git_transfer_command(binary: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = git_command(binary);
    command.args(["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=30"]);
    command
}

pub(crate) fn git_command(binary: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(binary);
    for name in codex_git_utils::GIT_REPOSITORY_ROUTING_ENV {
        command.env_remove(name);
    }
    // The callers capture the output, so nobody could answer a login prompt.
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

pub(crate) enum CommandError {
    Local(String),
    Transport(String),
    Deadline,
}

pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    context: &str,
    timeout: Duration,
) -> Result<Output, String> {
    run_command(command, context, timeout, None).map_err(|err| match err {
        CommandError::Local(detail) | CommandError::Transport(detail) => detail,
        CommandError::Deadline => unreachable!("no deadline supplied"),
    })
}

pub(crate) fn run_command(
    command: &mut Command,
    context: &str,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Output, CommandError> {
    let run = BlockingRun {
        deadline,
        timeout: Some(timeout),
        ..Default::default()
    };
    run_blocking(command, &COMMAND_POLICY, run).or_else(|failure| describe_failure(failure, context))
}

fn describe_failure(failure: CaptureFailure, context: &str) -> Result<Output, CommandError> {
    let local = |action: String, err: std::io::Error| {
        CommandError::Local(format!("failed to {action}: {err}"))
    };
    Err(match failure {
        CaptureFailure::Prepare(err) => local(format!("capture {context}"), err),
        CaptureFailure::Contain(err) => local(format!("contain {context}"), err),
        CaptureFailure::Spawn(err) => {
            CommandError::Transport(format!("failed to run {context}: {err}"))
        }
        CaptureFailure::Inspect(stream, err) => local(format!("inspect {context} {stream}"), err),
        CaptureFailure::Poll(err) => local(format!("poll {context}"), err),
        CaptureFailure::Read(stream, err) => local(format!("read {context} {stream}"), err),
        CaptureFailure::Release(err) => local(format!("release {context}"), err),
        CaptureFailure::Cancelled | CaptureFailure::OutputRefused => {
            unreachable!("plugin commands neither cancel nor refuse output")
        }
        CaptureFailure::TimedOut { captured: None, .. } => CommandError::Deadline,
        CaptureFailure::TimedOut { after, captured: Some(captured) } => {
            let bytes = captured
                .partial(CapturedStream::Stderr)
                .map_err(|err| local(format!("read {context} output"), err))?;
            let stderr = String::from_utf8_lossy(&bytes);
            let stderr = stderr.trim();
            let timed_out = format!("{context} timed out after {}s", after.as_secs());
            CommandError::Transport(if stderr.is_empty() {
                timed_out
            } else {
                format!("{timed_out}: {stderr}")
            })
        }
        CaptureFailure::LimitExceeded { stream, extent, limit, status: None, .. } => {
            CommandError::Transport(format!(
                "{context} {stream} output is {extent} bytes, exceeding the {limit}-byte limit"
            ))
        }
        CaptureFailure::LimitExceeded { status: Some(status), captured, .. } if !status.success() => {
            return truncated_output(status, &captured, context);
        }
        CaptureFailure::LimitExceeded { stream, extent, limit, .. } => CommandError::Local(format!(
            "failed to read {context} {stream}: command output is {extent} bytes, exceeding the {limit}-byte limit"
        )),
    })
}

/// A command that failed on its own reports its status and the start of its
/// output, even when it wrote too much at the end.
fn truncated_output(
    status: ExitStatus,
    captured: &CapturedOutput,
    context: &str,
) -> Result<Output, CommandError> {
    let read = |stream| {
        captured.partial(stream).map_err(|err| {
            CommandError::Local(format!("failed to read {context} {stream}: {err}"))
        })
    };
    Ok(Output {
        status,
        stdout: read(CapturedStream::Stdout)?,
        stderr: read(CapturedStream::Stderr)?,
    })
}

pub(crate) fn ensure_git_success(output: &Output, context: &str) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        Err(format!("{context} failed with status {}", output.status))
    } else {
        Err(format!(
            "{context} failed with status {}: {stderr}",
            output.status
        ))
    }
}
