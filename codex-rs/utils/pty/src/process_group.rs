//! Process-group helpers shared by pipe/pty and shell command execution.
//!
//! Unix children start in their own process group so cleanup and interrupt
//! signals cover descendants. Other platforms use their native process-tree
//! owner and these helpers are no-ops.

use std::io;

use tokio::process::Child;

/// Observe an owned child's exit while retaining its PID until tree cleanup.
/// The caller must not concurrently wait on or drop the child.
#[cfg(unix)]
pub async fn wait_for_exit_without_reaping(pid: u32) -> io::Result<()> {
    let pid = checked_process_id(pid)?;
    // Subscribe before checking status so an exit between waitid and recv
    // cannot be lost. SIGCHLD can coalesce or belong to a different child;
    // only waitid establishes that this owned child has exited.
    let mut exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
        .inspect_err(|error| log::warn!("SIGCHLD listener unavailable; polling owned child exit: {error}"))
        .ok();
    loop {
        if probe_owned_child_exit(pid)? {
            return Ok(());
        }
        // If signal setup or delivery fails, keep WNOWAIT ownership and
        // numeric group control rather than reaping a still-cancellable child.
        if let Some(listener) = exits.as_mut()
            && listener.recv().await.is_some()
        {
            continue;
        }
        exits = None;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Check an owned child's exit without releasing its PID to the OS.
/// Do not concurrently reap or drop that child.
#[cfg(unix)]
pub fn has_exited_without_reaping(pid: u32) -> io::Result<bool> {
    probe_owned_child_exit(checked_process_id(pid)?)
}

#[cfg(unix)]
fn probe_owned_child_exit(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        // SAFETY: zero is a valid initial siginfo_t representation; waitid
        // writes to this live value. WNOWAIT leaves the owned child unreaped.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != -1 {
            // SAFETY: successful waitid initializes the child-status fields.
            return Ok((unsafe { info.si_pid() }) != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Unlike a polling sleep, a Windows process handle wakes as soon as the
/// process exits. The caller retains the child and controls cancellation.
#[cfg(windows)]
pub fn wait_for_child_exit_timeout(
    child: &std::process::Child,
    timeout_ms: u32,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use winapi::shared::winerror::WAIT_TIMEOUT;
    use winapi::um::synchapi::WaitForSingleObject;
    const WAIT_OBJECT_0_RESULT: u32 = 0;
    const WAIT_FAILED_RESULT: u32 = u32::MAX;

    // SAFETY: the live, borrowed child owns the process handle for the call.
    match unsafe { WaitForSingleObject(child.as_raw_handle().cast(), timeout_ms) } {
        WAIT_OBJECT_0_RESULT | WAIT_TIMEOUT => Ok(()),
        WAIT_FAILED_RESULT => Err(io::Error::last_os_error()),
        result => Err(io::Error::other(format!("unexpected process wait result: 0x{result:08x}"))),
    }
}

#[cfg(target_os = "linux")]
pub fn set_parent_death_signal(parent_pid: libc::pid_t) -> io::Result<()> {
    // SAFETY: PR_SET_PDEATHSIG consumes the scalar SIGTERM argument and does not access caller-
    // owned memory.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getppid takes no pointers and has no memory or lifetime preconditions.
    if unsafe { libc::getppid() } != parent_pid {
        // SAFETY: SIGTERM is a valid signal number; raise does not borrow caller-owned memory.
        unsafe { libc::raise(libc::SIGTERM) };
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn set_parent_death_signal(_parent_pid: i32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn detach_from_tty() -> io::Result<()> {
    // SAFETY: setsid takes no arguments and does not access caller-owned memory.
    let result = unsafe { libc::setsid() };
    if result == -1 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EPERM) {
            return set_process_group();
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn detach_from_tty() -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_process_group() -> io::Result<()> {
    // SAFETY: The zero PID and group select the calling process; setpgid does not access
    // caller-owned memory.
    if unsafe { libc::setpgid(0, 0) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
pub fn set_process_group() -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn kill_process_group_by_pid(pid: u32) -> io::Result<()> {
    let pid = checked_process_id(pid)?;
    // SAFETY: getpgid takes only a scalar PID and reports invalid or missing processes through
    // its return value.
    let pgid = unsafe { libc::getpgid(pid) };
    if pgid == -1 {
        return ignore_missing_process(io::Error::last_os_error());
    }
    signal_process_group_id(pgid, libc::SIGKILL).map(|_| ())
}

#[cfg(not(unix))]
pub fn kill_process_group_by_pid(_pid: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn ignore_missing_process(error: io::Error) -> io::Result<()> {
    if error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(unix)]
fn checked_process_id(id: u32) -> io::Result<libc::pid_t> {
    libc::pid_t::try_from(id)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "process ID must be positive and fit pid_t",
            )
        })
}

#[cfg(unix)]
fn signal_process_group_id(pgid: libc::pid_t, signal: libc::c_int) -> io::Result<bool> {
    // SAFETY: killpg takes scalar group and signal identifiers; OS validation errors are
    // returned to the caller.
    if unsafe { libc::killpg(pgid, signal) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}

#[cfg(unix)]
pub fn terminate_process_group(process_group_id: u32) -> io::Result<bool> {
    signal_process_group_id(checked_process_id(process_group_id)?, libc::SIGTERM)
}

#[cfg(not(unix))]
pub fn terminate_process_group(_process_group_id: u32) -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
pub fn interrupt_process_group(process_group_id: u32) -> io::Result<()> {
    signal_process_group_id(checked_process_id(process_group_id)?, libc::SIGINT).map(|_| ())
}

#[cfg(not(unix))]
pub fn interrupt_process_group(_process_group_id: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn kill_process_group(process_group_id: u32) -> io::Result<()> {
    signal_process_group_id(checked_process_id(process_group_id)?, libc::SIGKILL).map(|_| ())
}

#[cfg(not(unix))]
pub fn kill_process_group(_process_group_id: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn kill_child_process_group(child: &mut Child) -> io::Result<()> {
    if let Some(pid) = child.id() {
        return kill_process_group_by_pid(pid);
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn kill_child_process_group(_child: &mut Child) -> io::Result<()> {
    Ok(())
}

