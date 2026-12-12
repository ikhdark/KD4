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
