//! Replacing one file by staging in the same directory and renaming, including the published-but-uncertain error.

mod symlink_target;
mod write_lock;

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use tempfile::NamedTempFile;
pub use symlink_target::SymlinkWritePaths;
pub use symlink_target::resolve_symlink_write_paths;
pub use write_lock::AtomicWriteLock;
pub use write_lock::acquire_atomic_write_lock;
pub use write_lock::acquire_resolved_atomic_write_lock;
pub use write_lock::atomic_write_lock_path;
pub use write_lock::try_acquire_atomic_write_lock;

#[derive(Debug)]
struct PublishedAtomicWriteError {
    destination: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for PublishedAtomicWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "replacement of {} may be installed, but its durability could not be confirmed: {}",
            self.destination.display(),
            self.source,
        )
    }
}

impl std::error::Error for PublishedAtomicWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Whether an atomic writer returned this error after replacing the destination.
pub fn atomic_write_error_was_published(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PublishedAtomicWriteError>)
}

pub fn write_atomically(write_path: &Path, contents: &str) -> io::Result<()> {
    write_bytes_atomically(write_path, contents.as_bytes())
}

/// Replaces the destination after synchronizing a same-directory temporary file.
/// Parent-directory synchronization is best-effort on Windows. An error after
/// replacement does not imply that the old contents remain installed.
pub fn write_bytes_atomically(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomically_with(write_path, |temporary| temporary.write_all(contents))
}

/// Streams into the same durable staging path as `write_bytes_atomically`.
/// An error from the callback leaves the destination unchanged.
pub fn write_atomically_with(
    write_path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    stage_and_replace(write_path, true, true, write)
}

/// Durable replacement retaining the destination's permissions and Windows DACL.
/// Resolve symlinks before calling. Pre-publication failures retain the old file.
pub fn write_bytes_atomically_preserving_permissions(
    write_path: &Path,
    contents: &[u8],
) -> io::Result<()> {
    write_bytes_atomically(write_path, contents)
}

/// Same-directory replacement without durability barriers or parent creation.
/// Preserves existing permissions. Sharing/access failures leave the original
/// intact; never fall back to truncating an existing file.
/// The caller resolves symlinks first. Replacement changes only the addressed
/// directory entry: other hardlinks deliberately retain the original bytes.
pub fn write_bytes_atomically_without_sync(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    stage_and_replace(write_path, false, false, |temporary| temporary.write_all(contents))
}

/// Replace the addressed directory entry after syncing its staged contents.
/// Retains existing permissions (including Windows owner/group/DACL), using the
/// current target's security if the entry is a symlink; never resolves the leaf
/// for publication. Unlike the durable writer, does not sync the parent: every
/// returned error is before publication. Intended for credential stores whose
/// error handling must not mistake installed credentials for a failed write.
pub fn write_bytes_atomically_with_file_sync(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    stage_and_replace(write_path, true, false, |temporary| temporary.write_all(contents))
}

/// Atomically replaces an existing file, preserving the security of its
/// locked preimage. Sync the directory after a confirmed replacement, with
/// best-effort directory synchronization on Windows. A sync error does not
/// undo a confirmed publication.
pub fn replace_bytes_preserving_security(
    write_path: &Path,
    original: &File,
    contents: &[u8],
) -> io::Result<()> {
    stage_and_replace_with_metadata(
        write_path, true, true, Some(original),
        |temporary| temporary.write_all(contents),
    )
}

fn stage_and_replace(
    write_path: &Path,
    sync: bool,
    sync_parent: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    stage_and_replace_with_metadata(write_path, sync, sync_parent, None, write)
}

fn stage_and_replace_with_metadata(
    write_path: &Path,
    sync: bool,
    sync_parent: bool,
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
    let uncertain_publication = |source: io::Error| {
        io::Error::new(
            source.kind(),
            PublishedAtomicWriteError {
                destination: write_path.to_path_buf(),
                source,
            },
        )
    };
    // std's Windows rename supports replacing a file held by an open reader.
    std::fs::rename(&path, write_path)?;
    if sync_parent {
        sync_parent_directory(parent).map_err(uncertain_publication)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn sync_parent_directory(parent: &Path) -> io::Result<()> {
    File::open(parent)?.sync_all()
}

#[cfg(windows)]
fn sync_parent_directory(parent: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let result = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)
        .and_then(|directory| directory.sync_all());
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}
