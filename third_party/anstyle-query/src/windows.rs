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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sets_both_required_bits_and_preserves_existing_bits() {
            let required = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            let unrelated = 0x2;
            for initial in [
                0,
                ENABLE_PROCESSED_OUTPUT,
                ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                unrelated,
            ] {
                let mut set = None;
                enable_mode(
                    || Ok(initial),
                    |mode| {
                        set = Some(mode);
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(set, Some(initial | required));
            }
            enable_mode(|| Ok(required | unrelated), |_| panic!("mode unchanged")).unwrap();
        }

        #[test]
        fn propagates_mode_errors_without_spurious_sets() {
            use std::io::{Error, ErrorKind};

            let err = enable_mode(
                || Err(Error::from(ErrorKind::PermissionDenied)),
                |_| panic!("no snapshot"),
            )
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            let err =
                enable_mode(|| Ok(0), |_| Err(Error::from(ErrorKind::Unsupported))).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Unsupported);
        }

        #[test]
        fn attempts_distinct_streams_independently_and_deduplicates_equal_handles() {
            use std::io::{Error, ErrorKind};

            let out = std::ptr::null_mut::<u8>().cast();
            let err = std::ptr::NonNull::<u8>::dangling().as_ptr().cast();
            for fail in [None, Some(out), Some(err)] {
                let mut calls = Vec::new();
                let res = enable_both(out, err, |handle| {
                    calls.push(handle);
                    if fail == Some(handle) {
                        return Err(Error::from(ErrorKind::BrokenPipe));
                    }
                    Ok(())
                });
                assert_eq!(calls, [out, err]);
                assert_eq!(res.is_err(), fail.is_some());
            }
            let mut calls = Vec::new();
            enable_both(out, out, |handle| {
                calls.push(handle);
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, [out]);
        }

        #[test]
        fn native_isolated_console() {
            use std::fs::OpenOptions;
            use std::os::windows::process::CommandExt;
            use std::process::{Command, Stdio};
            use windows_sys::Win32::System::Console::{
                GetConsoleProcessList, GetStdHandle, SetStdHandle, STD_ERROR_HANDLE,
                STD_OUTPUT_HANDLE,
            };

            const CHILD: &str = "ANSTYLE_QUERY_ISOLATED_CONSOLE_TEST_CHILD";
            const CREATE_NEW_CONSOLE: u32 = 0x10;
            if std::env::var_os(CHILD).is_none() {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "windows::windows_console::tests::native_isolated_console",
                        "--nocapture",
                    ])
                    .env(CHILD, "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .creation_flags(CREATE_NEW_CONSOLE)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
                return;
            }

            // Never change modes or standard handles if we did not get our own console.
            let mut processes = [0; 2];
            assert_eq!(
                unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) },
                1
            );
            assert_eq!(processes[0], std::process::id());

            let open_screen = || {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("CONOUT$")
                    .unwrap()
            };
            let input = OpenOptions::new()
                .read(true)
                .write(true)
                .open("CONIN$")
                .unwrap();
            let input_mode = || {
                let mut mode = 0;
                assert_ne!(
                    unsafe { GetConsoleMode(input.as_raw_handle(), &mut mode) },
                    0
                );
                mode
            };
            let input_before = input_mode();
            assert!(crate::windows::enable_virtual_terminal_processing_for(&input).is_err());
            assert_eq!(input_mode(), input_before);
            let out = open_screen();
            let err = open_screen();
            let out_handle = out.as_raw_handle();
            let err_handle = err.as_raw_handle();
            assert_ne!(out_handle, err_handle);

            let pipe_out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            let pipe_err = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
            let set_streams = |stdout, stderr| unsafe {
                assert_ne!(SetStdHandle(STD_OUTPUT_HANDLE, stdout), 0);
                assert_ne!(SetStdHandle(STD_ERROR_HANDLE, stderr), 0);
            };
            let mode = || {
                let mut mode = 0;
                assert_ne!(unsafe { GetConsoleMode(out_handle, &mut mode) }, 0);
                mode
            };
            let required = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            let unrelated = mode() & !required;
            let clear_mode = || {
                assert_ne!(unsafe { SetConsoleMode(out_handle, unrelated) }, 0);
            };

            assert_eq!(crate::windows::enable_ansi_colors(), Some(false));
            for (stdout, stderr, aggregate) in [
                (pipe_out, err_handle, false),
                (input.as_raw_handle(), err_handle, false),
                (out_handle, pipe_err, false),
                (out_handle, err_handle, true),
                (out_handle, out_handle, true),
            ] {
                clear_mode();
                set_streams(stdout, stderr);
                let result = crate::windows::enable_ansi_colors();
                let actual_mode = mode();
                set_streams(pipe_out, pipe_err);
                assert_eq!(result, Some(aggregate));
                assert_eq!(actual_mode, unrelated | required);
            }

            clear_mode();
            crate::windows::enable_virtual_terminal_processing_for(&err).unwrap();
            assert_eq!(mode(), unrelated | required);
            assert_eq!(input_mode(), input_before);
        }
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
