//! Low-level Win32 console styling. Coordinated calls take the standard stream
//! lock (if any) before the console lock. Other writers and Win32 callers do
//! not take this lock.

use std::io::{self, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, RawHandle};
use std::sync::{Mutex, MutexGuard};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};

type StdioColorResult = io::Result<(anstyle::AnsiColor, anstyle::AnsiColor)>;

// Stdout and stderr often use the same console screen buffer through
// different handles. Never take either stream lock while holding this lock.
static CONSOLE: Mutex<()> = Mutex::new(());

fn console_lock() -> MutexGuard<'static, ()> {
    CONSOLE.lock().unwrap_or_else(|err| err.into_inner())
}

/// Get the colors currently active on stdout's console.
///
/// Despite its historical name, this queries the current handle and does not
/// cache an error or return colors from an earlier console.
pub fn stdout_initial_colors() -> StdioColorResult {
    current_colors(io::stdout().as_raw_handle())
}

/// Get the colors currently active on stderr's console.
///
/// Despite its historical name, this queries the current handle and does not
/// cache an error or return colors from an earlier console.
pub fn stderr_initial_colors() -> StdioColorResult {
    current_colors(io::stderr().as_raw_handle())
}

fn current_colors(handle: RawHandle) -> StdioColorResult {
    let _guard = console_lock();
    NativeConsole(handle).attributes().map(inner::get_colors)
}

/// Apply colors to future writes, preserving non-color console attributes.
///
/// Flush buffered output first so those bytes are not affected.
pub fn set_colors<S: AsHandle>(
    stream: &mut S,
    fg: anstyle::AnsiColor,
    bg: anstyle::AnsiColor,
) -> io::Result<()> {
    let console = NativeConsole(stream.as_handle().as_raw_handle());
    let _guard = console_lock();
    let current = console.attributes()?;
    let desired = inner::with_colors(current, Some(fg), Some(bg));
    if desired != current {
        console.set_attributes(desired)?;
    }
    Ok(())
}

/// Get the colors currently active on the console.
pub fn get_colors<S: AsHandle>(stream: &S) -> StdioColorResult {
    current_colors(stream.as_handle().as_raw_handle())
}

trait Console {
    fn attributes(&self) -> io::Result<u16>;
    fn set_attributes(&self, attributes: u16) -> io::Result<()>;
}

struct NativeConsole(RawHandle);

impl Console for NativeConsole {
    fn attributes(&self) -> io::Result<u16> {
        inner::get_screen_buffer_info(self.0).map(|info| info.wAttributes)
    }

    fn set_attributes(&self, attributes: u16) -> io::Result<()> {
        inner::set_console_text_attributes(self.0, attributes)
    }
}

pub(crate) fn write_colored<S: AsRawHandle + Write>(
    stream: &mut S,
    fg: Option<anstyle::AnsiColor>,
    bg: Option<anstyle::AnsiColor>,
    data: &[u8],
) -> io::Result<usize> {
    if data.is_empty() {
        return Ok(0);
    }
    let handle = stream.as_raw_handle();
    if fg.is_none()
        && bg.is_none()
        && matches!(unsafe { GetFileType(handle) }, FILE_TYPE_DISK | FILE_TYPE_PIPE)
    {
        // A redirected write can block indefinitely. It cannot change a console
        // screen buffer and must not hold the lock needed by console writers.
        return stream.write(data);
    }
    write_with_console(stream, fg, bg, data, |_| NativeConsole(handle))
}

fn write_with_console<S: Write, C: Console>(
    stream: &mut S,
    fg: Option<anstyle::AnsiColor>,
    bg: Option<anstyle::AnsiColor>,
    data: &[u8],
    console: impl FnOnce(&S) -> C,
) -> io::Result<usize> {
    if data.is_empty() {
        return Ok(0);
    }
    let _guard = console_lock();
    if fg.is_none() && bg.is_none() {
        // A plain write to the console still needs to wait for any temporary
        // color change on the same screen buffer to be restored.
        return stream.write(data);
    }

    let console = console(stream);
    // Drain earlier bytes before taking the baseline: buffered ANSI may itself change it.
    stream.flush()?;
    let initial = console.attributes()?;
    let desired = inner::with_colors(initial, fg, bg);
    let changed = initial != desired;
    let write = (|| {
        if changed {
            console.set_attributes(desired)?;
        }
        stream.write(data)
    })();

    // Try both cleanup steps even if a previous operation failed. If the
    // flush failed, already accepted bytes may still drain in a later color.
    // Leaving the entire screen buffer styled until that time would also
    // change unrelated output, so restore the baseline now.
    let flush = stream.flush();
    // Even when no initial change was needed, payload bytes may contain a
    // console escape that updates attributes while writing.
    let restore = console.set_attributes(initial);
    crate::stream::finish_write(write, flush.and(restore))
}

mod inner {
    use std::io;
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::CONSOLE_CHARACTER_ATTRIBUTES;
    use windows_sys::Win32::System::Console::CONSOLE_SCREEN_BUFFER_INFO;
    use windows_sys::Win32::System::Console::FOREGROUND_BLUE;
    use windows_sys::Win32::System::Console::FOREGROUND_GREEN;
    use windows_sys::Win32::System::Console::FOREGROUND_INTENSITY;
    use windows_sys::Win32::System::Console::FOREGROUND_RED;

    const FOREGROUND_CYAN: CONSOLE_CHARACTER_ATTRIBUTES = FOREGROUND_BLUE | FOREGROUND_GREEN;
    const FOREGROUND_MAGENTA: CONSOLE_CHARACTER_ATTRIBUTES = FOREGROUND_BLUE | FOREGROUND_RED;
    const FOREGROUND_YELLOW: CONSOLE_CHARACTER_ATTRIBUTES = FOREGROUND_GREEN | FOREGROUND_RED;
    const FOREGROUND_WHITE: CONSOLE_CHARACTER_ATTRIBUTES =
        FOREGROUND_BLUE | FOREGROUND_GREEN | FOREGROUND_RED;

    pub(crate) fn get_screen_buffer_info(
        handle: RawHandle,
    ) -> io::Result<CONSOLE_SCREEN_BUFFER_INFO> {
        unsafe {
            let handle: HANDLE = handle as HANDLE;
            if handle.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "console is detached",
                ));
            }

            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if windows_sys::Win32::System::Console::GetConsoleScreenBufferInfo(handle, &mut info)
                != 0
            {
                Ok(info)
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    pub(crate) fn set_console_text_attributes(
        handle: RawHandle,
        attributes: CONSOLE_CHARACTER_ATTRIBUTES,
    ) -> io::Result<()> {
        unsafe {
            let handle: HANDLE = handle as HANDLE;
            if handle.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "console is detached",
                ));
            }

            if windows_sys::Win32::System::Console::SetConsoleTextAttribute(handle, attributes) != 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    pub(crate) fn get_colors(
        attributes: CONSOLE_CHARACTER_ATTRIBUTES,
    ) -> (anstyle::AnsiColor, anstyle::AnsiColor) {
        let bg = from_nibble(attributes >> 4);
        let fg = from_nibble(attributes);
        (fg, bg)
    }

    pub(crate) fn with_colors(
        mut attributes: CONSOLE_CHARACTER_ATTRIBUTES,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
    ) -> CONSOLE_CHARACTER_ATTRIBUTES {
        if let Some(fg) = fg {
            attributes = (attributes & !0x0f) | to_nibble(fg);
        }
        if let Some(bg) = bg {
            attributes = (attributes & !0xf0) | (to_nibble(bg) << 4);
        }
        attributes
    }

    fn from_nibble(color: CONSOLE_CHARACTER_ATTRIBUTES) -> anstyle::AnsiColor {
        if color & FOREGROUND_WHITE == FOREGROUND_WHITE {
            // 3 bits high
            anstyle::AnsiColor::White
        } else if color & FOREGROUND_CYAN == FOREGROUND_CYAN {
            // 2 bits high
            anstyle::AnsiColor::Cyan
        } else if color & FOREGROUND_YELLOW == FOREGROUND_YELLOW {
            // 2 bits high
            anstyle::AnsiColor::Yellow
        } else if color & FOREGROUND_MAGENTA == FOREGROUND_MAGENTA {
            // 2 bits high
            anstyle::AnsiColor::Magenta
        } else if color & FOREGROUND_RED == FOREGROUND_RED {
            // 1 bit high
            anstyle::AnsiColor::Red
        } else if color & FOREGROUND_GREEN == FOREGROUND_GREEN {
            // 1 bit high
            anstyle::AnsiColor::Green
        } else if color & FOREGROUND_BLUE == FOREGROUND_BLUE {
            // 1 bit high
            anstyle::AnsiColor::Blue
        } else {
            // 0 bits high
            anstyle::AnsiColor::Black
        }
        .bright(color & FOREGROUND_INTENSITY == FOREGROUND_INTENSITY)
    }

    fn to_nibble(color: anstyle::AnsiColor) -> CONSOLE_CHARACTER_ATTRIBUTES {
        let mut attributes = 0;
        attributes |= match color.bright(false) {
            anstyle::AnsiColor::Black => 0,
            anstyle::AnsiColor::Red => FOREGROUND_RED,
            anstyle::AnsiColor::Green => FOREGROUND_GREEN,
            anstyle::AnsiColor::Yellow => FOREGROUND_YELLOW,
            anstyle::AnsiColor::Blue => FOREGROUND_BLUE,
            anstyle::AnsiColor::Magenta => FOREGROUND_MAGENTA,
            anstyle::AnsiColor::Cyan => FOREGROUND_CYAN,
            anstyle::AnsiColor::White => FOREGROUND_WHITE,
            anstyle::AnsiColor::BrightBlack
            | anstyle::AnsiColor::BrightRed
            | anstyle::AnsiColor::BrightGreen
            | anstyle::AnsiColor::BrightYellow
            | anstyle::AnsiColor::BrightBlue
            | anstyle::AnsiColor::BrightMagenta
            | anstyle::AnsiColor::BrightCyan
            | anstyle::AnsiColor::BrightWhite => unreachable!("brights were toggled off"),
        };
        if color.is_bright() {
            attributes |= FOREGROUND_INTENSITY;
        }
        attributes
    }

    #[test]
    fn to_from_nibble() {
        const COLORS: [anstyle::AnsiColor; 16] = [
            anstyle::AnsiColor::Black,
            anstyle::AnsiColor::Red,
            anstyle::AnsiColor::Green,
            anstyle::AnsiColor::Yellow,
            anstyle::AnsiColor::Blue,
            anstyle::AnsiColor::Magenta,
            anstyle::AnsiColor::Cyan,
            anstyle::AnsiColor::White,
            anstyle::AnsiColor::BrightBlack,
            anstyle::AnsiColor::BrightRed,
            anstyle::AnsiColor::BrightGreen,
            anstyle::AnsiColor::BrightYellow,
            anstyle::AnsiColor::BrightBlue,
            anstyle::AnsiColor::BrightMagenta,
            anstyle::AnsiColor::BrightCyan,
            anstyle::AnsiColor::BrightWhite,
        ];
        for expected in COLORS {
            let nibble = to_nibble(expected);
            let actual = from_nibble(nibble);
            assert_eq!(expected, actual, "Intermediate: {nibble}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WinconStream;
    use anstyle::AnsiColor::{Blue, Red};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Flush,
        Query,
        Set(u16),
        Write(u16),
    }

    #[derive(Default)]
    struct State {
        calls: Vec<Call>,
        attributes: u16,
        payload: Vec<u8>,
        fail: Vec<usize>,
        short: Option<usize>,
    }

    impl State {
        fn call(&mut self, call: Call) -> io::Result<()> {
            self.calls.push(call);
            if self.fail.contains(&self.calls.len()) {
                Err(io::Error::from_raw_os_error(self.calls.len() as i32))
            } else {
                Ok(())
            }
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<State>>);

    impl Console for Fake {
        fn attributes(&self) -> io::Result<u16> {
            let mut state = self.0.borrow_mut();
            state.call(Call::Query)?;
            Ok(state.attributes)
        }

        fn set_attributes(&self, attributes: u16) -> io::Result<()> {
            let mut state = self.0.borrow_mut();
            state.call(Call::Set(attributes))?;
            state.attributes = attributes;
            Ok(())
        }
    }

    impl Write for Fake {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut state = self.0.borrow_mut();
            let attribute = state.attributes;
            state.call(Call::Write(attribute))?;
            let n = state.short.unwrap_or(data.len()).min(data.len());
            state.payload.extend_from_slice(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.borrow_mut().call(Call::Flush)
        }
    }

    #[test]
    fn empty_and_plain_writes_do_not_touch_console_apis_or_flush() {
        let mut stream = Fake::default();
        assert_eq!(
            write_with_console(&mut stream, Some(Red), Some(Blue), b"", |_| -> Fake {
                panic!("empty writes must not construct a console")
            })
            .unwrap(),
            0
        );
        assert_eq!(
            write_with_console(&mut stream, None, None, b"plain", |_| -> Fake {
                panic!("plain writes must not construct a console")
            })
            .unwrap(),
            5
        );
        assert_eq!(stream.0.borrow().calls, [Call::Write(0)]);
    }

    #[test]
    fn preserves_all_bits_and_only_replaces_requested_fields() {
        use Call::*;
        let mut stream = Fake::default();
        for (fg, bg, styled) in [
            (Some(Red), None, 0xc014),
            (None, Some(Blue), 0xc017),
            (Some(Red), Some(Blue), 0xc014),
        ] {
            {
                let mut state = stream.0.borrow_mut();
                state.calls.clear();
                state.attributes = 0xc017;
            }
            assert_eq!(
                write_with_console(&mut stream, fg, bg, b"x", Clone::clone).unwrap(),
                1
            );
            let state = stream.0.borrow();
            if state.attributes == styled {
                assert_eq!(
                    state.calls,
                    [Flush, Query, Write(styled), Flush, Set(0xc017)]
                );
            } else {
                assert_eq!(
                    state.calls,
                    [Flush, Query, Set(styled), Write(styled), Flush, Set(0xc017)]
                );
            }
            assert_eq!(state.attributes, 0xc017);
        }

        assert_eq!(inner::with_colors(0xffff, None, Some(Blue)), 0xff1f);
    }

    #[test]
    fn native_transaction_faults_preserve_primary_error_and_try_restoring() {
        use Call::*;
        for (fail, calls) in [
            (vec![1], vec![Flush]),
            (vec![2], vec![Flush, Query]),
            (vec![3], vec![Flush, Query, Set(0x14), Flush, Set(0x17)]),
            (
                vec![4],
                vec![Flush, Query, Set(0x14), Write(0x14), Flush, Set(0x17)],
            ),
            (
                vec![4, 5],
                vec![Flush, Query, Set(0x14), Write(0x14), Flush, Set(0x17)],
            ),
        ] {
            let mut stream = Fake::default();
            {
                let mut state = stream.0.borrow_mut();
                state.fail.clone_from(&fail);
                state.attributes = 0x17;
            }
            let error =
                write_with_console(&mut stream, Some(Red), None, b"x", Clone::clone).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(fail[0] as i32));
            assert_eq!(stream.0.borrow().calls, calls);
            assert_eq!(stream.0.borrow().attributes, 0x17);
            assert_eq!(
                write_with_console(&mut stream, None, None, b"later", Clone::clone).unwrap(),
                5
            );
            assert_eq!(stream.0.borrow().calls.last(), Some(&Write(0x17)));
        }
    }

    #[test]
    fn native_transaction_faults_keep_accepted_progress() {
        for fault in [vec![5], vec![6], vec![5, 6]] {
            for short in [None, Some(1)] {
                let mut stream = Fake::default();
                {
                    let mut state = stream.0.borrow_mut();
                    state.fail.clone_from(&fault);
                    state.short = short;
                    state.attributes = 0x17;
                }
                let mut buf: &[u8] = b"abc";
                while !buf.is_empty() {
                    let n = write_with_console(&mut stream, Some(Red), None, buf, Clone::clone)
                        .unwrap();
                    assert_eq!(n, short.unwrap_or(buf.len()).min(buf.len()));
                    buf = &buf[n..];
                }
                let state = stream.0.borrow();
                assert_eq!(state.payload, b"abc");
                assert_eq!(state.calls[5], Call::Set(0x17));
                if !fault.contains(&6) {
                    assert_eq!(state.attributes, 0x17);
                }
            }
        }
    }

    #[test]
    fn serializes_the_snapshot_through_restoration_across_streams() {
        use std::sync::mpsc::sync_channel;
        use std::thread;

        let (started, first_in_write) = sync_channel(0);
        let (resume, wait) = sync_channel(0);

        struct PausedWriter {
            fake: Fake,
            started: std::sync::mpsc::SyncSender<()>,
            wait: std::sync::mpsc::Receiver<()>,
        }
        impl Write for PausedWriter {
            fn flush(&mut self) -> io::Result<()> {
                self.fake.flush()
            }
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.started.send(()).unwrap();
                self.wait.recv().unwrap();
                self.fake.write(data)
            }
        }

        let first = thread::spawn(move || {
            let mut stream = PausedWriter {
                fake: Fake::default(),
                started,
                wait,
            };
            write_with_console(&mut stream, Some(Red), None, b"a", |s| s.fake.clone()).unwrap();
        });
        first_in_write.recv().unwrap();
        // The owner must still hold the same guard used by both streams at actual
        // payload I/O; a guard around the attribute setter alone does not suffice.
        let held_during_write =
            matches!(CONSOLE.try_lock(), Err(std::sync::TryLockError::WouldBlock));
        let (started, second_ready) = sync_channel(0);
        let second = thread::spawn(move || {
            started.send(()).unwrap();
            let mut stream = Fake::default();
            write_with_console(&mut stream, Some(Blue), None, b"b", Clone::clone).unwrap();
        });
        second_ready.recv().unwrap();
        resume.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        assert!(held_during_write);
    }

    #[test]
    fn real_redirected_streams_and_isolated_console() {
        use std::fs::OpenOptions;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::System::Console::{
            GetConsoleProcessList, GetStdHandle, ReadConsoleOutputAttribute, SetStdHandle,
            STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };

        const CHILD: &str = "ANSTYLE_WINCON_ISOLATED_CONSOLE_TEST_CHILD";
        const CREATE_NEW_CONSOLE: u32 = 0x10;
        let stdio = || (io::stdout(), io::stderr());
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "windows::tests::real_redirected_streams_and_isolated_console",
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
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("plain-to-stdout-pipe"));
            assert!(String::from_utf8_lossy(&output.stderr).contains("plain-to-stderr-pipe"));
            return;
        }

        let mut processes = [0; 2];
        assert_eq!(
            unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) },
            1
        );
        assert_eq!(processes[0], std::process::id());

        let (mut stdout, mut stderr) = stdio();
        // Both redirected on first use. Their initial-color query still errors,
        // but neither this error nor subsequent handle replacement can poison output.
        assert!(stdout_initial_colors().is_err());
        assert!(stderr_initial_colors().is_err());
        let stdout_bytes = b"plain-to-stdout-pipe\n";
        let stderr_bytes = b"plain-to-stderr-pipe\n";

        struct ObserveLock<S> {
            stream: S,
            console_locked: bool,
        }
        impl<S: AsRawHandle> AsRawHandle for ObserveLock<S> {
            fn as_raw_handle(&self) -> RawHandle {
                self.stream.as_raw_handle()
            }
        }
        impl<S: Write> Write for ObserveLock<S> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.console_locked = CONSOLE.try_lock().is_err();
                self.stream.write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.stream.flush()
            }
        }
        {
            let mut observed = ObserveLock {
                stream: stdout.lock(),
                console_locked: false,
            };
            assert_eq!(
                write_colored(&mut observed, None, None, stdout_bytes).unwrap(),
                stdout_bytes.len()
            );
            assert!(!observed.console_locked, "pipe I/O must not hold the console lock");
        }
        assert_eq!(
            stderr.write_colored(None, None, stderr_bytes).unwrap(),
            stderr_bytes.len()
        );

        let screen = OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .unwrap();
        let screen_handle = screen.as_raw_handle();
        let baseline = 0x37;
        NativeConsole(screen_handle)
            .set_attributes(baseline)
            .unwrap();

        let old = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        assert_ne!(unsafe { SetStdHandle(STD_OUTPUT_HANDLE, screen_handle) }, 0);
        {
            let mut observed = ObserveLock {
                stream: stdout.lock(),
                console_locked: false,
            };
            assert_eq!(write_colored(&mut observed, None, None, b"p").unwrap(), 1);
            assert!(observed.console_locked, "console I/O must hold the console lock");
            observed.flush().unwrap();
        }
        assert_ne!(unsafe { SetStdHandle(STD_OUTPUT_HANDLE, old) }, 0);

        for (number, fg, desired) in [
            (STD_OUTPUT_HANDLE, Red, 0x34),
            (STD_ERROR_HANDLE, Blue, 0x31),
        ] {
            let old = unsafe { GetStdHandle(number) };
            assert_ne!(unsafe { SetStdHandle(number, screen_handle) }, 0);

            let before = inner::get_screen_buffer_info(screen_handle).unwrap();
            let (colors, written) = if number == STD_OUTPUT_HANDLE {
                (
                    stdout_initial_colors(),
                    stdout.write_colored(Some(fg), None, b"x"),
                )
            } else {
                (
                    stderr_initial_colors(),
                    stderr.write_colored(Some(fg), None, b"x"),
                )
            };
            let after = inner::get_screen_buffer_info(screen_handle).unwrap();
            assert_ne!(unsafe { SetStdHandle(number, old) }, 0);
            assert_eq!(colors.unwrap(), inner::get_colors(baseline));
            assert_eq!(written.unwrap(), 1);
            assert_eq!(after.wAttributes, baseline);
            let mut actual = 0;
            let mut count = 0;
            assert_ne!(
                unsafe {
                    ReadConsoleOutputAttribute(
                        screen_handle,
                        &mut actual,
                        1,
                        before.dwCursorPosition,
                        &mut count,
                    )
                },
                0
            );
            assert_eq!(count, 1);
            assert_eq!(actual, desired);
        }
    }
}
