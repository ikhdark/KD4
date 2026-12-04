use std::os::windows::io::{AsRawHandle, BorrowedHandle, RawHandle};

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

pub(crate) fn console_mode(handle: BorrowedHandle<'_>) -> Option<u32> {
    let mut mode = 0;
    // The borrowed handle is valid for this call and mode is writable.
    let handle = handle.as_raw_handle();
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return None;
    }
    // GetConsoleMode also succeeds on input handles, whose flags overlap
    // the output flags. Never enable VT output processing on a console input.
    let mut info = std::mem::MaybeUninit::<ScreenBufferInfo>::uninit();
    (unsafe { GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) } != 0).then_some(mode)
}

pub(crate) fn enable_vt(handle: BorrowedHandle<'_>, mode: u32) -> bool {
    let desired = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    // Preserve other flags and skip SetConsoleMode if VT is already enabled.
    mode == desired || unsafe { SetConsoleMode(handle.as_raw_handle(), desired) != 0 }
}

#[repr(C)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
struct ScreenBufferInfo {
    size: Coord,
    cursor: Coord,
    attributes: u16,
    window: [i16; 4],
    maximum_window_size: Coord,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleMode(handle: RawHandle, mode: *mut u32) -> i32;
    fn GetConsoleScreenBufferInfo(handle: RawHandle, info: *mut ScreenBufferInfo) -> i32;
    fn SetConsoleMode(handle: RawHandle, mode: u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AutoStream;
    use std::fs::File;
    use std::io::Write as _;
    use std::os::windows::io::{AsHandle, FromRawHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn target_specific_adaptation_on_disposable_windows_console() {
        const CHILD: &str = "ANSTREAM_TARGET_SPECIFIC_CONSOLE_TEST";
        let child = std::env::var(CHILD).ok();
        if child.is_none() {
            let modes = ["stdout", "stderr", "independent"];
            #[cfg(feature = "wincon")]
            let modes = modes.into_iter().chain(["native"]);
            for mode in modes {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "windows::tests::target_specific_adaptation_on_disposable_windows_console",
                        "--nocapture",
                    ])
                    .env(CHILD, mode)
                    .env_remove("TERM")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .creation_flags(0x10) // CREATE_NEW_CONSOLE
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let result = if mode == "stdout" {
                    &output.stderr
                } else {
                    &output.stdout
                };
                assert!(
                    result.windows(18).any(|w| w == b"anstream-test-done"),
                    "{mode}: {output:?}"
                );
            }
            return;
        }

        // Only touch Windows console modes and std handles in our own child.
        let mut processes = [0; 2];
        assert_eq!(
            unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) },
            1
        );
        assert_eq!(processes[0], std::process::id());
        let fresh_screen = || {
            let raw = unsafe {
                CreateConsoleScreenBuffer(0xc000_0000, 3, std::ptr::null(), 1, std::ptr::null_mut())
            };
            assert_ne!(raw as isize, -1, "{}", std::io::Error::last_os_error());
            assert!(!raw.is_null());
            unsafe { File::from_raw_handle(raw) }
        };

        let target = fresh_screen();
        let independent = fresh_screen();
        let required = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        for screen in [&target, &independent] {
            let mode = console_mode(screen.as_handle()).unwrap();
            assert_ne!(
                unsafe { SetConsoleMode(screen.as_raw_handle(), mode & !required) },
                0
            );
        }
        let baseline = console_mode(target.as_handle()).unwrap();
        let input = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap();
        let mut input_mode = 0;
        assert_ne!(
            unsafe { GetConsoleMode(input.as_raw_handle(), &mut input_mode) },
            0
        );
        assert_eq!(console_mode(input.as_handle()), None);
        let _ = AutoStream::always(input.try_clone().unwrap());
        let mut final_input_mode = 0;
        assert_ne!(
            unsafe { GetConsoleMode(input.as_raw_handle(), &mut final_input_mode) },
            0
        );
        assert_eq!(input_mode, final_input_mode);
        const OUT: u32 = (-11_i32) as u32;
        const ERR: u32 = (-12_i32) as u32;
        let style = "\x1b[91mX\x1b[0m";

        match child.as_deref() {
            Some("stdout") => {
                let saved = unsafe { GetStdHandle(OUT) };
                assert_ne!(unsafe { SetStdHandle(OUT, target.as_raw_handle()) }, 0);
                let mut stream = AutoStream::always(std::io::stdout());
                assert!(stream.is_terminal());
                stream.write_all(style.as_bytes()).unwrap();
                stream.flush().unwrap();
                assert_ne!(unsafe { SetStdHandle(OUT, saved) }, 0);
                eprintln!("anstream-test-done");
            }
            Some("stderr") => {
                let saved = unsafe { GetStdHandle(ERR) };
                assert_ne!(unsafe { SetStdHandle(ERR, target.as_raw_handle()) }, 0);
                #[cfg(feature = "auto")]
                {
                    crate::ColorChoice::Always.write_global();
                    let buffer = crate::_macros::to_adapted_string(
                        &format_args!("{style}"),
                        &std::io::stderr(),
                    );
                    assert_eq!(
                        console_mode(target.as_handle()).unwrap(),
                        baseline | required
                    );
                    assert_eq!(buffer, style);
                    std::io::stderr().write_all(buffer.as_bytes()).unwrap();
                }
                #[cfg(not(feature = "auto"))]
                {
                    let mut stream = AutoStream::always(std::io::stderr());
                    assert!(stream.is_terminal());
                    stream.write_all(style.as_bytes()).unwrap();
                    stream.flush().unwrap();
                }
                assert_ne!(unsafe { SetStdHandle(ERR, saved) }, 0);
                println!("anstream-test-done");
            }
            Some("independent") => {
                let mut stream = AutoStream::always(target.try_clone().unwrap());
                assert!(stream.is_terminal());
                stream.write_all(style.as_bytes()).unwrap();
                stream.flush().unwrap();
                assert_eq!(console_mode(independent.as_handle()).unwrap() & required, 0);
                println!("anstream-test-done");
            }
            #[cfg(feature = "wincon")]
            Some("native") => {
                let before = anstyle_wincon::windows::get_colors(&target).unwrap();
                let mut stream = crate::WinconStream::new(target.try_clone().unwrap());
                stream.write_all(style.as_bytes()).unwrap();
                stream.flush().unwrap();
                assert_eq!(
                    anstyle_wincon::windows::get_colors(&target).unwrap(),
                    before
                );
                println!("anstream-test-done");
            }
            _ => unreachable!(),
        }
        let expected_mode = if child.as_deref() == Some("native") {
            baseline
        } else {
            baseline | required
        };
        assert_eq!(console_mode(target.as_handle()).unwrap(), expected_mode);
        let mut attr = 0;
        let mut read = 0;
        assert_ne!(
            unsafe {
                ReadConsoleOutputAttribute(
                    target.as_raw_handle(),
                    &mut attr,
                    1,
                    Coord { x: 0, y: 0 },
                    &mut read,
                )
            },
            0
        );
        assert_eq!(read, 1);
        assert_eq!(attr & 0xf, 0xc, "first cell must be bright red");
    }

    extern "system" {
        fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
        fn CreateConsoleScreenBuffer(
            access: u32,
            share: u32,
            attrs: *const core::ffi::c_void,
            flags: u32,
            data: *mut core::ffi::c_void,
        ) -> RawHandle;
        fn GetStdHandle(kind: u32) -> RawHandle;
        fn SetStdHandle(kind: u32, handle: RawHandle) -> i32;
        fn ReadConsoleOutputAttribute(
            handle: RawHandle,
            attributes: *mut u16,
            length: u32,
            coords: Coord,
            read: *mut u32,
        ) -> i32;
    }
}
