//! Owns driving a captured command on the calling thread.

use std::io;
use std::io::Seek;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use winapi::um::winbase::CREATE_NO_WINDOW;

use crate::ManagedRootProcess;
use crate::WINDOWS_CREATE_SUSPENDED;
use crate::process_group::wait_for_child_exit_timeout;

use super::CaptureFailure;
use super::CapturePolicy;
use super::CapturedOutput;
use super::HelperAdmission;
use super::HelperConsole;

/// Longest wait between two looks at output growth and cancellation. The end of
/// the process wakes the wait at once.
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const CLEANUP_LIMIT: Duration = Duration::from_secs(5);

/// The input, time and cancellation of one blocking run.
#[derive(Clone, Copy, Default)]
pub struct BlockingRun<'a> {
    /// Bytes for stdin; closed when `None`.
    pub input: Option<&'a [u8]>,
    /// Ends the run at this moment, whatever it is doing.
    pub deadline: Option<Instant>,
    /// Time the command may run, counted from its start.
    pub timeout: Option<Duration>,
    pub cancelled: Option<&'a AtomicBool>,
}

/// Run `command` to its end. Its stdio and creation flags are set here.
pub fn run_blocking(
    command: &mut Command,
    policy: &CapturePolicy,
    run: BlockingRun<'_>,
) -> Result<Output, CaptureFailure> {
    let check_cancelled = || match run.cancelled {
        Some(cancelled) if cancelled.load(Ordering::Acquire) => Err(CaptureFailure::Cancelled),
        _ => Ok(()),
    };
    let check_before_start = || {
        check_cancelled()?;
        if run.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(CaptureFailure::TimedOut { after: Duration::ZERO, captured: None });
        }
        Ok(())
    };
    check_before_start()?;
    command.stdin(input_file(run.input).map_err(CaptureFailure::Prepare)?);
    let mut captured = CapturedOutput::create(policy).map_err(CaptureFailure::Prepare)?;
    captured.redirect(command).map_err(CaptureFailure::Prepare)?;
    command.creation_flags(creation_flags(policy.console));
    let managed = match policy.admission {
        HelperAdmission::Counted => ManagedRootProcess::reserve(),
        HelperAdmission::Uncounted => ManagedRootProcess::contain_uncharged(),
    }
    .map_err(CaptureFailure::Contain)?;
    check_before_start()?;
    let mut child = HelperChild {
        child: command.spawn().map_err(CaptureFailure::Spawn)?,
        managed,
        released: false,
    };
    // The child is still suspended: an abandoned command never runs at all.
    check_cancelled()?;
    child
        .managed
        .attach_and_resume(child.child.id())
        .map_err(CaptureFailure::Contain)?;

    let start = Instant::now();
    let allowed = [
        run.timeout,
        run.deadline.map(|deadline| deadline.saturating_duration_since(start)),
    ]
    .into_iter()
    .flatten()
    .min();
    let status = loop {
        check_cancelled()?;
        (captured, _) = captured.within_limits(None)?;
        if let Some(status) = child.child.try_wait().map_err(CaptureFailure::Poll)? {
            break status;
        }
        let mut interval = POLL_INTERVAL;
        if let Some(allowed) = allowed {
            let remaining = allowed.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                drop(child);
                return Err(CaptureFailure::TimedOut { after: allowed, captured: Some(captured) });
            }
            interval = interval.min(remaining);
        }
        // A remainder below one millisecond still waits instead of spinning.
        wait_for_child_exit_timeout(&child.child, interval.as_millis().max(1) as u32)
            .map_err(CaptureFailure::Poll)?;
    };
    let (captured, extents) = captured.within_limits(Some(status))?;
    let output = captured.read(status, &extents)?;
    if policy.descendants.outlive(status) {
        child.managed.preserve_descendants().map_err(CaptureFailure::Release)?;
        child.released = true;
    }
    Ok(output)
}

fn creation_flags(console: HelperConsole) -> u32 {
    WINDOWS_CREATE_SUSPENDED
        | match console {
            HelperConsole::Shared => 0,
            HelperConsole::Hidden => CREATE_NO_WINDOW,
        }
}

/// File-backed input needs no pipe writer that could block or outlive the run.
fn input_file(input: Option<&[u8]>) -> io::Result<Stdio> {
    let Some(input) = input else {
        return Ok(Stdio::null());
    };
    let mut file = tempfile::tempfile()?;
    file.write_all(input)?;
    file.rewind()?;
    Ok(Stdio::from(file))
}

/// Ends the whole tree on drop unless its descendants were released.
struct HelperChild {
    child: Child,
    managed: ManagedRootProcess,
    released: bool,
}

impl Drop for HelperChild {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let _ = self.managed.terminate();
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        // The root may never have reached the Job. Bound this wait as well; the
        // Job keeps its kill-on-close.
        let _ = self.child.kill();
        let deadline = Instant::now() + CLEANUP_LIMIT;
        while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
            let _ = wait_for_child_exit_timeout(&self.child, POLL_INTERVAL.as_millis() as u32);
        }
    }
}