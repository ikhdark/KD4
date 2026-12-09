//! Windows source-generation observation, for use in the calling process.
//! A matching stamp is evidence of no observed drift, not an atomic snapshot.

use std::ffi::{OsString, c_void};
use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, RawHandle};
use std::path::Path;

const FILE_BASIC_INFO_CLASS: i32 = 0;
const FILE_ID_INFO_CLASS: i32 = 18;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x7;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const ERROR_INVALID_DATA: u32 = 13;
const ERROR_INVALID_PARAMETER: u32 = 87;
const MAX_PATH_UNITS: usize = 32_767;
const LOOKUP_ERROR: u64 = 1 << 32;
const QUERY_ERROR: u64 = 2 << 32;
const INPUT_ERROR: u64 = 3 << 32;

#[repr(C)]
#[derive(Default)]
struct FileBasicInfo {
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    attributes: u32,
}

#[repr(C)]
#[derive(Default)]
struct FileIdInfo {
    volume_serial: u64,
    file_id: [u8; 16],
}

/// Version 1 ABI: 32 bytes, with fields at offsets 0, 8, and 24.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceObservation {
    pub volume_serial: u64,
    pub file_id: [u8; 16],
    /// Raw signed Windows FILE_BASIC_INFO.ChangeTime (100 ns ticks).
    pub change_time_100ns: i64,
}

const _: () = {
    assert!(size_of::<FileBasicInfo>() == 40);
    assert!(size_of::<FileIdInfo>() == 24);
    assert!(size_of::<SourceObservation>() == 32);
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(
        file: RawHandle,
        class: i32,
        output: *mut c_void,
        bytes: u32,
    ) -> i32;
}

pub fn observe_handle(file: BorrowedHandle<'_>) -> io::Result<SourceObservation> {
    let mut basic = FileBasicInfo::default();
    let mut identity = FileIdInfo::default();
    // Each selector writes its matching, aligned Windows structure while
    // the handle is borrowed. Read GetLastError before any further calls.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_BASIC_INFO_CLASS,
            (&mut basic as *mut FileBasicInfo).cast(),
            size_of::<FileBasicInfo>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            (&mut identity as *mut FileIdInfo).cast(),
            size_of::<FileIdInfo>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    // Filesystems which don't supply a change time or identity must not
    // turn lack of generation evidence into a matching stamp.
    if basic.change_time <= 0 || identity.file_id == [0; 16] {
        return Err(io::Error::from_raw_os_error(ERROR_INVALID_DATA as i32));
    }
    Ok(SourceObservation {
        volume_serial: identity.volume_serial,
        file_id: identity.file_id,
        change_time_100ns: basic.change_time,
    })
}

/// Match the caller's following stat semantics; source-link admission is
/// still the inventory/open owner's job. Directory handles also allow a
/// candidate that has become a directory to be distinguished from absence.
fn open_observation_path(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ_WRITE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn observation_error(phase: u64, error: io::Error) -> u64 {
    let code = error
        .raw_os_error()
        .filter(|code| *code != 0)
        .map_or(ERROR_INVALID_DATA, |code| code as u32);
    phase | u64::from(code)
}

fn write_observation(observed: io::Result<SourceObservation>, output: *mut SourceObservation) -> u64 {
    match observed {
        Ok(observed) => {
            // The public ABI requires a live, aligned output buffer.
            unsafe { output.write(observed) };
            0
        }
        Err(error) => observation_error(QUERY_ERROR, error),
    }
}

/// Return 0 on success; do not write output on error. The low 32 bits carry
/// the Win32 error, with phase in the high bits: 1 path lookup/open, 2 handle
/// query, 3 invalid ABI input. Only lookup can establish path absence.
///
/// # Safety
/// A non-null path must reference `path_len` readable UTF-16 units for an
/// accepted length. A non-null output must address writable, aligned storage
/// for one observation, disjoint from the path. Both are borrowed for this call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn kdr_source_observe_path_v1(
    path: *const u16,
    path_len: usize,
    output: *mut SourceObservation,
) -> u64 {
    if path.is_null() || output.is_null() || path_len == 0 || path_len > MAX_PATH_UNITS {
        return INPUT_ERROR | u64::from(ERROR_INVALID_PARAMETER);
    }
    let path = unsafe { std::slice::from_raw_parts(path, path_len) };
    if path.contains(&0) {
        return INPUT_ERROR | u64::from(ERROR_INVALID_PARAMETER);
    }
    let path = OsString::from_wide(path);
    match open_observation_path(Path::new(&path)) {
        Ok(file) => write_observation(observe_handle(file.as_handle()), output),
        Err(error) => observation_error(LOOKUP_ERROR, error),
    }
}

/// Same result contract as the path entrypoint, on an already-open file.
///
/// # Safety
/// Other than null and INVALID_HANDLE_VALUE, `file` must be a live file
/// handle for the call's duration. A non-null output must address writable,
/// aligned storage for one observation. This function never closes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn kdr_source_observe_handle_v1(
    file: RawHandle,
    output: *mut SourceObservation,
) -> u64 {
    if file.is_null() || file as isize == -1 || output.is_null() {
        return INPUT_ERROR | u64::from(ERROR_INVALID_PARAMETER);
    }
    let file = unsafe { BorrowedHandle::borrow_raw(file) };
    write_observation(observe_handle(file), output)
}
