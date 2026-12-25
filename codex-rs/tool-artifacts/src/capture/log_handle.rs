//! Owns the native handles of a command log file.

use std::fs::File;
use std::path::Path;

#[cfg(windows)]
pub(super) fn discard_unpublished_command_log(file: &File, _path: &Path) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileDispositionInfo, ReOpenFile, SetFileInformationByHandle,
    };

    // Acquire delete access only on failure. Do not make a successful log
    // write depend on delete permissions, or reopen a mutable pathname.
    // SAFETY: the original disk handle still pins the created object.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a new owned handle; transfer it once.
    let rollback = unsafe { File::from_raw_handle(handle) };
    let mut info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: rollback has DELETE access and the buffer matches the class.
    let result = unsafe {
        SetFileInformationByHandle(
            rollback.as_raw_handle(),
            FileDispositionInfo,
            (&mut info as *mut FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn discard_unpublished_command_log(file: &File, path: &Path) -> std::io::Result<()> {
    // Only remove a path that still names the unpublished object we own.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = file.metadata()?;
        let current = std::fs::symlink_metadata(path)?;
        if current.is_file() && original.dev() == current.dev() && original.ino() == current.ino() {
            return std::fs::remove_file(path);
        }
    }
    let _ = (file, path);
    Err(std::io::Error::other("command log path ownership could not be verified"))
}

#[cfg(not(windows))]
pub(super) fn command_log_read_handle(file: &File, path: &Path) -> std::io::Result<File> {
    let (read, _) = super::super::open_regular_artifact(path)
        .map_err(|error| std::io::Error::other(error.for_model()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = file.metadata()?;
        let current = read.metadata()?;
        if original.dev() != current.dev() || original.ino() != current.ino() {
            return Err(std::io::Error::other("command log path no longer names its writer"));
        }
    }
    let _ = file;
    Ok(read)
}

#[cfg(windows)]
pub(super) fn command_log_read_handle(file: &File, _path: &Path) -> std::io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
    };
    // Reopen the same object, never the mutable pathname. The producer keeps its
    // original write handle until finish; all published snapshots get read access.
    // SAFETY: `file` owns a live synchronous disk handle. A successful reopen
    // returns a new owned handle, transferred exactly once into File below.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, 0) };
    if handle == INVALID_HANDLE_VALUE {
        // Unsupported filesystems retain the old capture behavior and simply
        // miss the optional recovery cache while their write handle is alive.
        file.try_clone()
    } else {
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}
