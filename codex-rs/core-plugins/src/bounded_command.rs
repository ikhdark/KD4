//! Synchronous, bounded subprocess capture for Git, Node and npm.
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

const COMMAND_MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
const COMMAND_INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(1);
const COMMAND_MAX_POLL_INTERVAL: Duration = Duration::from_millis(100);

// These variables can redirect Git away from the repository selected by `-C`,
// or inject command-scoped configuration into the sync commands.
const REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES: &[&str] = &[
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

pub(crate) fn git_command(binary: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(binary);
    for name in REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES {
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

// Retain the Windows Job until every error path has terminated and reaped
// the root. Successful commands may intentionally leave a Git daemon running.
struct CommandChild {
    child: std::process::Child,
    #[cfg(windows)]
    managed: codex_utils_pty::ManagedRootProcess,
    completed: bool,
}

impl CommandChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for CommandChild {
    fn drop(&mut self) {
        if !self.completed {
            #[cfg(windows)]
            let _ = self.managed.terminate();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// When `run_command_with_timeout` next checks the child for exit and output growth.
///
/// Helper commands such as `rev-parse` usually exit well inside one maximum interval, so checks
/// back off from a short first delay. They still land on every multiple of the maximum interval,
/// so no command is observed later than with fixed-interval polling.
struct CommandPollSchedule {
    backoff: Duration,
    next_fixed_poll: Duration,
}

impl CommandPollSchedule {
    fn new() -> Self {
        Self {
            backoff: COMMAND_INITIAL_POLL_INTERVAL,
            next_fixed_poll: COMMAND_MAX_POLL_INTERVAL,
        }
    }

    fn delay_after(&mut self, elapsed: Duration) -> Duration {
        while self.next_fixed_poll <= elapsed {
            self.next_fixed_poll += COMMAND_MAX_POLL_INTERVAL;
        }
        let delay = self.backoff.min(self.next_fixed_poll - elapsed);
        self.backoff = self
            .backoff
            .saturating_mul(2)
            .min(COMMAND_MAX_POLL_INTERVAL);
        delay
    }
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
    // Pipes cannot be collected only after try_wait: Git may fill a pipe before
    // exiting, and descendants may retain its write end after timeout. Temporary
    // files let the synchronous caller poll without either kind of pipe wait.
    let capture = || {
        tempfile::NamedTempFile::new().map_err(|err| CommandError::Local(format!("failed to capture {context}: {err}")))
    };
    let stdout = capture()?;
    let stderr = capture()?;
    command
        .stdin(Stdio::null())
        .stdout(
            stdout
                .as_file()
                .try_clone()
                .map_err(|err| CommandError::Local(format!("failed to capture {context}: {err}")))?,
        )
        .stderr(
            stderr
                .as_file()
                .try_clone()
                .map_err(|err| CommandError::Local(format!("failed to capture {context}: {err}")))?,
        );
    #[cfg(windows)]
    let managed = {
        use std::os::windows::process::CommandExt;
        let managed = codex_utils_pty::ManagedRootProcess::reserve()
            .map_err(|err| CommandError::Local(format!("failed to contain {context}: {err}")))?;
        managed
            .require_descendant_containment()
            .map_err(|err| CommandError::Local(format!("failed to contain {context}: {err}")))?;
        command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED | 0x08000000);
        managed
    };
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(CommandError::Deadline);
    }
    let child = command
        .spawn()
        .map_err(|err| CommandError::Transport(format!("failed to run {context}: {err}")))?;
    let mut child = CommandChild {
        child,
        #[cfg(windows)]
        managed,
        completed: false,
    };
    #[cfg(windows)]
    child
        .managed
        .attach_and_resume(child.child.id())
        .map_err(|err| CommandError::Local(format!("failed to contain {context}: {err}")))?;
    let start = Instant::now();
    let timeout = deadline.map_or(timeout, |deadline| {
        timeout.min(deadline.saturating_duration_since(start))
    });
    let mut poll_schedule = CommandPollSchedule::new();
    let status = loop {
        for (stream, capture) in [("stdout", &stdout), ("stderr", &stderr)] {
            let extent = capture
                .as_file()
                .metadata()
                .map_err(|err| CommandError::Local(format!("failed to inspect {context} {stream}: {err}")))?
                .len();
            if extent > COMMAND_MAX_OUTPUT_BYTES {
                return Err(CommandError::Transport(format!(
                    "{context} {stream} output is {extent} bytes, exceeding the {COMMAND_MAX_OUTPUT_BYTES}-byte limit"
                )));
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => return Err(CommandError::Local(format!("failed to poll {context}: {err}"))),
        }
        if start.elapsed() >= timeout {
            drop(child);
            let bytes = read_captured_output(&stderr, false)
                .map_err(|err| CommandError::Local(format!("failed to read {context} output: {err}")))?;
            let stderr = String::from_utf8_lossy(&bytes);
            let stderr = stderr.trim();
            return if stderr.is_empty() {
                Err(CommandError::Transport(format!(
                    "{context} timed out after {}s",
                    timeout.as_secs()
                )))
            } else {
                Err(CommandError::Transport(format!(
                    "{context} timed out after {}s: {stderr}",
                    timeout.as_secs()
                )))
            };
        }
        let elapsed = start.elapsed();
        std::thread::sleep(
            poll_schedule
                .delay_after(elapsed)
                .min(timeout.saturating_sub(elapsed)),
        );
    };
    let output = Output {
        status,
        stdout: read_captured_output(&stdout, status.success())
            .map_err(|err| CommandError::Local(format!("failed to read {context} stdout: {err}")))?,
        stderr: read_captured_output(&stderr, status.success())
            .map_err(|err| CommandError::Local(format!("failed to read {context} stderr: {err}")))?,
    };
    if output.status.success() {
        #[cfg(windows)]
        child
            .managed
            .preserve_descendants()
            .map_err(|err| CommandError::Local(format!("failed to release {context}: {err}")))?;
        child.completed = true;
    }
    Ok(output)
}

fn read_captured_output(
    file: &tempfile::NamedTempFile,
    require_complete: bool,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let extent = file.as_file().metadata()?.len();
    if require_complete && extent > COMMAND_MAX_OUTPUT_BYTES {
        return Err(std::io::Error::other(format!(
            "command output is {extent} bytes, exceeding the {COMMAND_MAX_OUTPUT_BYTES}-byte limit"
        )));
    }
    // Reopening provides an independent cursor.
    // Read only this extent even if a successful helper continues writing.
    let extent = extent.min(COMMAND_MAX_OUTPUT_BYTES);
    let mut bytes = Vec::with_capacity(extent as usize);
    file.reopen()?.take(extent).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != extent {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "command capture shortened",
        ));
    }
    Ok(bytes)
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
