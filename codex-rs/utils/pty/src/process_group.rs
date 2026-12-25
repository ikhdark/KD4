//! Wait on the Windows handle of an owned child.

use std::io;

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
        result => Err(io::Error::other(unexpected_wait_result(result))),
    }
}

#[cfg(windows)]
pub(crate) fn unexpected_wait_result(result: u32) -> String {
    format!("unexpected process wait result: 0x{result:08x}")
}
