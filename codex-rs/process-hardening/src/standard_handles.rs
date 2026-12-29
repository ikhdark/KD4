//! Keeps this process's standard handles out of the processes it starts.

use windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE;
use windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::SetHandleInformation;
use windows_sys::Win32::System::Console::GetStdHandle;
use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;
use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;

/// A child gets every inheritable handle of its parent, also when its own
/// standard handles are redirected. One that outlives this process would then
/// hold the pipes of this process's client open. A child that is meant to share
/// them still does: `Stdio::inherit` passes it an inheritable duplicate.
///
/// Call before starting threads or processes.
pub fn stop_standard_handle_inheritance() -> std::io::Result<()> {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: the call takes a scalar and returns a handle this process owns.
        let handle = unsafe { GetStdHandle(id) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: Windows checks the handle; only its inherit flag changes.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            // A closed standard handle cannot be inherited.
            if error.raw_os_error() != Some(ERROR_INVALID_HANDLE as i32) {
                return Err(error);
            }
        }
    }
    Ok(())
}
