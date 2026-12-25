//! Owns opening or creating one child relative to a pinned parent handle through the native API.

use std::ffi::OsStr;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Foundation::OBJ_DONT_REPARSE;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Foundation::STATUS_FILE_IS_A_DIRECTORY;
use windows_sys::Win32::Foundation::STATUS_REPARSE_POINT_ENCOUNTERED;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Security::SECURITY_QUALITY_OF_SERVICE;
use windows_sys::Win32::Security::SecurityIdentification;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;

use super::path_mismatch;
use crate::directory_guard::NtCreateFile;

// Match the WDK ABI without enabling its kernel-mode bindings for this crate.
#[repr(C)]
pub(super) struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UNICODE_STRING,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const SECURITY_QUALITY_OF_SERVICE,
}

#[repr(C)]
union IoStatus {
    status: NTSTATUS,
    pointer: *mut c_void,
}

#[repr(C)]
pub(super) struct IoStatusBlock {
    status: IoStatus,
    information: usize,
}

const FILE_OPEN: u32 = 1;

const FILE_CREATE: u32 = 2;

const FILE_DIRECTORY_FILE: u32 = 1;

const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0020;

const FILE_NON_DIRECTORY_FILE: u32 = 0x0040;

const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x4000;

const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Open one existing object relative to an already-open directory. The
/// caller still checks the returned object's type and reparse attributes.
pub(crate) fn open_pinned_existing(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    backup_semantics: bool,
) -> io::Result<File> {
    let type_options = if backup_semantics {
        FILE_OPEN_FOR_BACKUP_INTENT
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | type_options, FILE_OPEN)
}

/// Create one new regular file without reopening any pathname component.
pub(crate) fn create_pinned_new(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
) -> io::Result<File> {
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE, FILE_CREATE)
}

pub(super) fn create_pinned_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    open_pinned(parent, name, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_DIRECTORY_FILE, FILE_CREATE)
}

fn open_pinned(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    options: u32,
    disposition: u32,
) -> io::Result<File> {
    let mut wide = name.encode_wide().collect::<Vec<_>>();
    let invalid_component = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded open requires one native child name",
        )
    };
    if wide.is_empty()
        || matches!(wide.as_slice(), [0x2e] | [0x2e, 0x2e])
        || wide.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(invalid_component());
    }
    let length = wide
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|bytes| u16::try_from(bytes).ok())
        .ok_or_else(invalid_component)?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: wide.as_mut_ptr(),
    };
    let qos = SECURITY_QUALITY_OF_SERVICE {
        Length: size_of::<SECURITY_QUALITY_OF_SERVICE>() as u32,
        ImpersonationLevel: SecurityIdentification,
        ContextTrackingMode: 0, // Static tracking, as in SECURITY_IDENTIFICATION.
        EffectiveOnly: 0,
    };
    let attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &name,
        // Start at the parent object rather than looking up its name again.
        // Refuse any reparse that the filesystem or a filter still reports.
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null(),
        security_quality_of_service: &qos,
    };
    let mut status_block = IoStatusBlock {
        status: IoStatus {
            pointer: ptr::null_mut(),
        },
        information: 0,
    };
    let mut handle = ptr::null_mut();
    // SAFETY: parent keeps the root handle alive, the counted UTF-16 name and
    // attributes live throughout the synchronous call, and both outputs are
    // valid writable storage.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            share_mode,
            disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | options,
            ptr::null(),
            0,
        )
    };
    if status == STATUS_REPARSE_POINT_ENCOUNTERED {
        return Err(path_mismatch(
            io::ErrorKind::PermissionDenied,
            "guarded open refuses a reparse point",
        ));
    }
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS value and uses no pointers.
        let error = io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) as i32 });
        return Err(if status == STATUS_FILE_IS_A_DIRECTORY {
            path_mismatch(error.kind(), error.to_string())
        } else {
            error
        });
    }
    // SAFETY: NtCreateFile succeeded and transferred ownership of this handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}
