//! Owns waiting out a short-lived holder that denies a rename, an open or a deletion.

use std::io;
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

/// Scanners, and readers that do not share deletion, deny publication and cleanup briefly.
/// Retry only those denials, within a bound, before reporting them. `operation` must have
/// no effect when it is denied.
pub(crate) fn retry_transient_denial<T>(operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_after(&[10, 40, 100, 250], operation)
}

/// For replacing a whole file. Its caller can hold a lock that others wait for, and the
/// readers of the credential store give up after 250 ms.
pub(crate) fn retry_denied_replacement<T>(operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_after(&[10, 40, 100], operation)
}

fn retry_after<T>(delays_ms: &[u64], mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for &delay_ms in delays_ms {
        match operation() {
            Err(error)
                if error.raw_os_error().is_some_and(|code| {
                    code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32
                }) =>
            {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    operation()
}
