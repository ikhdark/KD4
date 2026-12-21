//! Bounded synchronous Git subprocesses. Asynchronous metadata probes share the
//! file-backed output limits and final byte checks, but supervise their own children.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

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
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Git operation cancelled; working files may be partially changed; inspect before retrying",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Git operation exceeded 30 seconds; working files may be partially changed; inspect before retrying",
            ));
        }
        Ok(())
    }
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

/// Use temporary files, not pipe-reader threads which can outlive cancellation.
/// The existing Windows Job owner contains filters/helpers before they can run.
pub(crate) fn run_git_output(
    command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> std::io::Result<std::process::Output> {
    run_git_output_with_input(command, stdout_limit, control, None)
}

/// File-backed stdin preserves the same bounded process lifetime without a
/// pipe writer that could block or outlive cancellation.
pub(crate) fn run_git_output_with_input(
    mut command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    control.check()?;
    let stdin = if let Some(input) = input {
        use std::io::Seek;
        use std::io::Write;
        let mut file = tempfile::tempfile()?;
        file.write_all(input)?;
        file.rewind()?;
        std::process::Stdio::from(file)
    } else {
        std::process::Stdio::null()
    };
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    command
        .stdin(stdin)
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    #[cfg(windows)]
    let managed = {
        use std::os::windows::process::CommandExt;
        command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
        codex_utils_pty::ManagedRootProcess::reserve()?
    };
    control.check()?;
    let mut child = SyncGitChild {
        child: command.spawn()?,
        #[cfg(windows)]
        managed,
    };
    #[cfg(windows)]
    {
        control.check()?;
        child.managed.attach_and_resume(child.child.id())?;
    }
    let status = loop {
        control.check()?;
        check_git_output_limits(&stdout, &stderr, stdout_limit)?;
        if let Some(status) = child.child.try_wait()? {
            control.check()?;
            break status;
        }
        let remaining = control.deadline.saturating_duration_since(Instant::now());
        let interval = Duration::from_millis(5).min(remaining);
        if !interval.is_zero() {
            #[cfg(windows)]
            codex_utils_pty::process_group::wait_for_child_exit_timeout(
                &child.child,
                interval.as_millis() as u32,
            )?;
        }
    };
    let output = read_git_output(stdout, stderr, status, stdout_limit)?;
    control.check()?;
    Ok(output)
}

struct SyncGitChild {
    child: std::process::Child,
    #[cfg(windows)]
    managed: codex_utils_pty::ManagedRootProcess,
}

impl Drop for SyncGitChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = self.managed.terminate();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            // Bound the cleanup observer too; the Job retains kill-on-close.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }
    }
}
