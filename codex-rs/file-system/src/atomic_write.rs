//! Replacing one file by staging in the same directory and renaming.

mod symlink_target;
mod write_lock;

use std::fs::File;
use std::io;
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;
use crate::transient_denial::retry_denied_replacement;
pub use symlink_target::SymlinkWritePaths;
pub use symlink_target::resolve_symlink_write_paths;
pub use write_lock::AtomicWriteLock;
pub use write_lock::acquire_atomic_write_lock;
pub use write_lock::acquire_resolved_atomic_write_lock;
pub use write_lock::try_acquire_atomic_write_lock;

pub fn write_atomically(write_path: &Path, contents: &str) -> io::Result<()> {
    write_bytes_atomically(write_path, contents.as_bytes())
}

/// Replaces the destination after synchronizing a same-directory temporary file, keeping
/// existing permissions, owner, group and DACL. For a symlink these are its target's; only
/// the addressed entry is replaced, so resolve links first to write through them.
///
/// Every error means that the old file is still installed. The rename itself is not flushed,
/// so a power loss can bring the old contents back.
pub fn write_bytes_atomically(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomically_with(write_path, |temporary| temporary.write_all(contents))
}

/// Streams into the same synchronized staging path as `write_bytes_atomically`.
/// An error from the callback leaves the destination unchanged.
pub fn write_atomically_with(
    write_path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    stage_and_replace(write_path, true, write)
}

/// Same-directory replacement without durability barriers or parent creation.
/// Preserves existing permissions. Sharing/access failures leave the original
/// intact; never fall back to truncating an existing file.
/// The caller resolves symlinks first. Replacement changes only the addressed
/// directory entry: other hardlinks deliberately retain the original bytes.
pub fn write_bytes_atomically_without_sync(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    stage_and_replace(write_path, false, |temporary| temporary.write_all(contents))
}

/// Like `write_bytes_atomically`, with the metadata of the existing file's locked preimage.
pub fn replace_bytes_preserving_security(
    write_path: &Path,
    original: &File,
    contents: &[u8],
) -> io::Result<()> {
    stage_and_replace_with_metadata(
        write_path, true, Some(original),
        |temporary| temporary.write_all(contents),
    )
}

fn stage_and_replace(
    write_path: &Path,
    sync: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    stage_and_replace_with_metadata(write_path, sync, None, write)
}

fn stage_and_replace_with_metadata(
    write_path: &Path,
    sync: bool,
    original: Option<&File>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = write_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no parent directory", write_path.display()),
        )
    })?;
    if sync {
        std::fs::create_dir_all(parent)?;
    }
    let metadata = match original {
        Some(original) => original.metadata(),
        None => std::fs::metadata(write_path),
    };
    let permissions = match metadata {
        Ok(metadata) => Some(crate::file_security::writable_permissions(&metadata)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut temporary = NamedTempFile::new_in(parent)?;
    if permissions.is_some() {
        crate::file_security::copy_file_security(write_path, temporary.path())?;
    }
    write(temporary.as_file_mut())?;
    temporary.flush()?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    if sync {
        temporary.as_file().sync_all()?;
    }
    // Clear Windows temporary attributes, then retain cleanup on rename failure.
    let (_file, path) = temporary.keep().map_err(|error| error.error)?;
    let path = tempfile::TempPath::try_from_path(path)?;
    // std's Windows rename replaces a file under an open reader, but only one that shares
    // deletion. Most programs do not, so wait briefly for them.
    retry_denied_replacement(|| std::fs::rename(&path, write_path))
}
