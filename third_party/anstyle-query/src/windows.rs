//! Windows-specific style queries

#[cfg(windows)]
mod windows_console {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetConsoleScreenBufferInfo, SetConsoleMode, CONSOLE_MODE,
        CONSOLE_SCREEN_BUFFER_INFO, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    };

    fn enable_mode(
        get: impl FnOnce() -> std::io::Result<CONSOLE_MODE>,
        set: impl FnOnce(CONSOLE_MODE) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let current = get()?;
        let desired = current | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        if desired != current {
            set(desired)?;
        }
        Ok(())
    }

    pub(crate) fn enable_vt(handle: RawHandle) -> std::io::Result<()> {
        if handle.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "console is detached",
            ));
        }
        // Input and output modes use overlapping bits. GetConsoleMode
        // accepts either kind of handle, so verify this is a screen buffer.
        let mut info = std::mem::MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
        if unsafe { GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        enable_mode(
            || {
                let mut current = 0;
                if unsafe { GetConsoleMode(handle, &mut current) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(current)
            },
            |desired| {
                if unsafe { SetConsoleMode(handle, desired) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            },
        )
    }

    fn enable_both(
        stdout: RawHandle,
        stderr: RawHandle,
        mut enable: impl FnMut(RawHandle) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let stdout_result = enable(stdout);
        if stdout == stderr {
            return stdout_result;
        }
        let stderr_result = enable(stderr);
        stdout_result.and(stderr_result)
    }

    pub(crate) fn enable_virtual_terminal_processing() -> std::io::Result<()> {
        enable_both(
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
            enable_vt,
        )
    }

    #[inline]
    pub(crate) fn enable_ansi_colors() -> Option<bool> {
        Some(enable_virtual_terminal_processing().is_ok())
    }

}

#[cfg(not(windows))]
mod windows_console {
    #[inline]
    pub(crate) fn enable_ansi_colors() -> Option<bool> {
        None
    }
}

/// Enable ANSI escape processing on stdout and stderr.
///
/// On Windows, both handles are attempted independently (identical handles are
/// attempted once), and returns `Some(true)` only if both support enabling it.
/// `Some(false)` does not imply that neither handle was changed. Use
/// `enable_virtual_terminal_processing_for` to work with only one destination.
///
/// On non-Windows systems, returns `None`.
pub fn enable_ansi_colors() -> Option<bool> {
    windows_console::enable_ansi_colors()
}

/// Enable ANSI escape processing on both stdout and stderr.
///
/// Both handles are attempted independently (identical handles are attempted
/// once). Returns the first error, if any, without undoing another handle's
/// successful change.
#[cfg(windows)]
pub fn enable_virtual_terminal_processing() -> std::io::Result<()> {
    windows_console::enable_virtual_terminal_processing()
}

/// Enable ANSI escape processing on one Windows console output stream.
///
/// This enables both processed output and virtual terminal processing, preserving
/// all other mode bits. A redirected file or pipe is not a Windows console screen
/// buffer and returns an error.
#[cfg(windows)]
pub fn enable_virtual_terminal_processing_for(
    stream: &impl std::os::windows::io::AsRawHandle,
) -> std::io::Result<()> {
    windows_console::enable_vt(stream.as_raw_handle())
}
