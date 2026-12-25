//! Owns renaming or deleting a file through its open native handle.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_RENAME_INFO;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
use crate::conditional_mutation::NtSetInformationFile;

pub(super) fn delete_handle(file: &File) -> io::Result<()> {
    let mut info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: the owned handle has DELETE access and info has the exact native layout.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&mut info as *mut FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ABI of the WDK IO_STATUS_BLOCK: a status/pointer union followed by ULONG_PTR.
#[repr(C)]
pub(super) struct RenameIoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

const NATIVE_FILE_RENAME_INFORMATION: i32 = 10;

pub(super) fn rename_handle(file: &File, directory: &File, destination: &OsStr) -> io::Result<()> {
    let name: Vec<u16> = destination.encode_wide().collect();
    if name.is_empty()
        || matches!(name.as_slice(), [0x2e] | [0x2e, 0x2e])
        || name.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded rename requires one native child name",
        ));
    }
    // The native FILE_RENAME_INFORMATION has the same layout as
    // FILE_RENAME_INFO, but accepts an open root handle with a counted name.
    let bytes = std::mem::offset_of!(FILE_RENAME_INFO, FileName) + (name.len() + 1) * 2;
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let mut status_block = RenameIoStatusBlock {
        status_or_pointer: 0,
        information: 0,
    };
    // SAFETY: pointer-aligned storage includes the counted filename. Zero
    // initialization sets ReplaceIfExists=false. Both synchronous handles and
    // the writable status block remain live throughout the call.
    let status = unsafe {
        (*info).RootDirectory = directory.as_raw_handle();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*info).FileName.as_mut_ptr(), name.len());
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            info.cast(),
            bytes as u32,
            NATIVE_FILE_RENAME_INFORMATION,
        )
    };
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS and uses no pointers.
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status) as i32
        }));
    }
    Ok(())
}
