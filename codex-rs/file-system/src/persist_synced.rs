//! Commit an already flushed same-directory temporary file without reopening or rewriting its bytes.
#![deny(clippy::print_stdout, clippy::print_stderr)]
use std::io;
use std::path::Path;

use crate::native_path::windows_path_z;
use crate::transient_denial::retry_denied_replacement;

pub fn persist_synced_file(
    temporary: tempfile::NamedTempFile,
    cache_path: &Path,
) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let destination = windows_path_z(cache_path)?;
    let source = windows_path_z(temporary.path())?;
    // Clear the temporary attribute before renaming; keep staged-path cleanup
    // on failure, without reopening or rewriting the already synced contents.
    let (_file, path) = temporary.keep().map_err(|error| error.error)?;
    let mut cleanup = tempfile::TempPath::try_from_path(path)?;
    // The contents were flushed above. Commit the same-directory rename with
    // write-through; flushing a read-only directory handle fails on Windows.
    // SAFETY: both paths are live NUL-terminated strings for this call.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        // MoveFileExW cannot replace a file that a reader has open, such as a scanner
        // or a backup. std's rename can if the reader shares deletion, so wait briefly for one that
        // does not. It lacks the write-through of the usual path.
        retry_denied_replacement(|| std::fs::rename(&cleanup, cache_path))?;
    }
    cleanup.disable_cleanup(true);
    Ok(())
}
