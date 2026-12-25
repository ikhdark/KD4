//! Owns running a diagnostic command under a deadline.

use std::path::Path;
use std::time::Duration;

use std::ffi::OsStr;
use std::process::Command;
use std::process::Output;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;
use codex_utils_pty::captured_command::run_supervised;

pub(super) const NO_VERSION_OUTPUT: &str = "command produced no version output";

const DIAGNOSTIC_OUTPUT_LIMIT: u64 = 64 * 1024;

const DIAGNOSTIC_POLICY: CapturePolicy = CapturePolicy {
    stdout_limit: DIAGNOSTIC_OUTPUT_LIMIT,
    stderr_limit: Some(DIAGNOSTIC_OUTPUT_LIMIT),
    admission: HelperAdmission::Uncounted,
    console: HelperConsole::Shared,
    descendants: HelperDescendants::OutliveExit(|_| true),
};

/// Version, Git and desktop queries have a deadline but no output limit.
pub(super) const UNLIMITED_POLICY: CapturePolicy = CapturePolicy {
    stdout_limit: u64::MAX,
    stderr_limit: Some(u64::MAX),
    ..DIAGNOSTIC_POLICY
};

pub(in crate::doctor) async fn command_output_with_timeout(
    command: Command,
    duration: Duration,
) -> Result<Output, String> {
    let described = format!(
        "{:?} {:?}",
        command.get_program(),
        command.get_args().collect::<Vec<_>>()
    );
    run_supervised(command, &UNLIMITED_POLICY, duration, |_| true)
        .await
        .map_err(|failure| match failure {
            CaptureFailure::TimedOut { .. } => {
                format!("{described} timed out after {} ms", duration.as_millis())
            }
            failure => failure.to_string(),
        })
}

pub(super) async fn command_version_lines(path: &Path) -> Result<Vec<String>, String> {
    let mut command = Command::new(path);
    command.arg("--version");
    let output = command_output_with_timeout(command, Duration::from_secs(5)).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if !output.status.success() {
        let detail = lines.first().map(String::as_str).unwrap_or("no output");
        return Err(format!("exit {}: {detail}", output.status));
    }
    if lines.is_empty() {
        return Err(NO_VERSION_OUTPUT.to_string());
    }
    Ok(lines)
}

pub(super) fn run_command<I, S>(program: &str, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    successful_command_stdout(run_command_with_timeout(
        program,
        args,
        Duration::from_secs(5),
    )?)
}

pub(super) fn successful_command_stdout(output: Output) -> Result<String, String> {
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("exited with status {}", output.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn run_command_with_timeout<I, S>(
    program: &str,
    args: I,
    timeout: Duration,
) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command.args(args);
    let run = BlockingRun { timeout: Some(timeout), ..Default::default() };
    run_blocking(&mut command, &DIAGNOSTIC_POLICY, run).map_err(|failure| match failure {
        CaptureFailure::TimedOut { .. } => format!(
            "diagnostic command {program:?} timed out after {} ms",
            timeout.as_millis()
        ),
        CaptureFailure::LimitExceeded { .. } => "diagnostic command output limit exceeded".to_string(),
        failure => failure.to_string(),
    })
}
