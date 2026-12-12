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

}
