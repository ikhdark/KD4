//! Wait on the Windows handle of an owned child.

use std::io;

/// Unlike a polling sleep, a Windows process handle wakes as soon as the
/// process exits. The caller retains the child and controls cancellation.
pub fn wait_for_child_exit_timeout(
    child: &std::process::Child,
    timeout_ms: u32,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: the live, borrowed child owns the process handle for the call.
    match unsafe { WaitForSingleObject(child.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        result => Err(io::Error::other(unexpected_wait_result(result))),
    }
}

pub(crate) fn unexpected_wait_result(result: u32) -> String {
    format!("unexpected process wait result: 0x{result:08x}")
}
