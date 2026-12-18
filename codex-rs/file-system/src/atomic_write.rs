use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use tempfile::NamedTempFile;

pub struct SymlinkWritePaths {
    pub read_path: Option<PathBuf>,
    pub write_path: PathBuf,
}

pub fn resolve_symlink_write_paths(path: &Path) -> io::Result<SymlinkWritePaths> {
    let mut current = AbsolutePathBuf::from_absolute_path(path)
        .map(AbsolutePathBuf::into_path_buf)
        .unwrap_or_else(|_| path.to_path_buf());
    let mut visited = HashSet::new();

    loop {
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SymlinkWritePaths {
                    read_path: Some(current.clone()),
                    write_path: current,
                });
            }
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            return Ok(SymlinkWritePaths {
                read_path: Some(current.clone()),
                write_path: current,
            });
        }
        if !visited.insert(current.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("symlink cycle while resolving {}", path.display()),
            ));
        }
        let target = std::fs::read_link(&current)?;
        let next = if target.is_absolute() {
            AbsolutePathBuf::from_absolute_path(&target)
        } else if let Some(parent) = current.parent() {
            AbsolutePathBuf::try_resolve_literal_path_against_base(&target, parent)
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("symlink {} has no parent directory", current.display()),
            ));
        };
        current = next?.into_path_buf();
    }
}

pub struct AtomicWriteLock {
    file: File,
}

impl Drop for AtomicWriteLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

pub fn atomic_write_lock_path(write_path: &Path) -> io::Result<PathBuf> {
    let file_name = write_path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no file name", write_path.display()),
        )
    })?;
    let mut lock_name = OsString::from(".");
    lock_name.push(file_name);
    lock_name.push(".lock");
    Ok(write_path.with_file_name(lock_name))
}

pub fn acquire_atomic_write_lock(write_path: &Path) -> io::Result<AtomicWriteLock> {
    let file = open_atomic_write_lock(write_path)?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(AtomicWriteLock { file })
}

/// Lock the resolved destination, then recheck aliases before reading or writing.
/// All cooperative config writers must use the same physical target lock.
pub fn acquire_resolved_atomic_write_lock(
    path: &Path,
) -> io::Result<(SymlinkWritePaths, AtomicWriteLock)> {
    let resolve = || -> io::Result<SymlinkWritePaths> {
        let mut paths = resolve_symlink_write_paths(path)?;
        let parent = paths.write_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "write target has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        let name = paths.write_path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "write target has no file name")
        })?;
        paths.write_path = std::fs::canonicalize(parent)?.join(name);
        #[cfg(windows)]
        match std::fs::canonicalize(&paths.write_path) {
            Ok(existing) => paths.write_path = existing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        paths.read_path = Some(paths.write_path.clone());
        Ok(paths)
    };
    let paths = resolve()?;
    let lock = acquire_atomic_write_lock(&paths.write_path)?;
    if resolve()?.write_path != paths.write_path {
        return Err(io::Error::other(
            "write target changed while acquiring its persistence lock; retry the edit",
        ));
    }
    Ok((paths, lock))
}

/// Attempts the same transaction lock without waiting for another writer.
/// `None` means contention; filesystem errors are still reported to the caller.
pub fn try_acquire_atomic_write_lock(write_path: &Path) -> io::Result<Option<AtomicWriteLock>> {
    let file = open_atomic_write_lock(write_path)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(AtomicWriteLock { file })),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn open_atomic_write_lock(write_path: &Path) -> io::Result<File> {
    let lock_path = atomic_write_lock_path(write_path)?;
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
}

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
    stage_and_replace(write_path, true, true, false, write)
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
    write_bytes_atomically_impl(write_path, contents, false)
}

/// Replace the addressed directory entry after syncing its staged contents.
/// Retains existing permissions (including Windows owner/group/DACL), using the
/// current target's security if the entry is a symlink; never resolves the leaf
/// for publication. Unlike the durable writer, does not sync the parent: every
/// returned error is before publication. Intended for credential stores whose
/// error handling must not mistake installed credentials for a failed write.
pub fn write_bytes_atomically_with_file_sync(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    stage_and_replace(write_path, true, false, false, |temporary| temporary.write_all(contents))
}

/// Replace credential bytes with write-through publication on Windows and a
/// directory sync on Unix, retaining the addressed entry's access permissions.
/// Use `atomic_write_error_was_published` to detect an uncertain publication:
/// such an error is not permission to switch to a different credential store.
pub fn write_credential_bytes_durably(write_path: &Path, contents: &[u8]) -> io::Result<()> {
    stage_and_replace(write_path, true, false, true, |temporary| temporary.write_all(contents))
}

fn write_bytes_atomically_impl(write_path: &Path, contents: &[u8], sync: bool) -> io::Result<()> {
    stage_and_replace(write_path, sync, sync, false, |temporary| temporary.write_all(contents))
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
        write_path, true, true, false, Some(original),
        |temporary| temporary.write_all(contents),
    )
}

fn stage_and_replace(
    write_path: &Path,
    sync: bool,
    sync_parent: bool,
    write_through: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    stage_and_replace_with_metadata(write_path, sync, sync_parent, write_through, None, write)
}

fn stage_and_replace_with_metadata(
    write_path: &Path,
    sync: bool,
    sync_parent: bool,
    write_through: bool,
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
        Ok(metadata) => {
            if metadata.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "destination is read-only",
                ));
            }
            Some(metadata.permissions())
        }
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
    if write_through {
        if let Err(error) = rename_write_through(&path, write_path, parent) {
            // A same-directory move takes away the staged name. If we cannot
            // prove the source still exists, leave reconciliation to the caller.
            return Err(if path.try_exists().unwrap_or(false) { error } else {
                uncertain_publication(error)
            });
        }
    } else {
        // std's Windows rename supports replacing a file held by an open reader.
        std::fs::rename(&path, write_path)?;
    }
    if sync_parent {
        sync_parent_directory(parent).map_err(uncertain_publication)?;
    }
    Ok(())
}

#[cfg(windows)]
fn rename_write_through(source: &Path, destination: &Path, parent: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let parent = std::fs::canonicalize(parent)?;
    let wide_child = |path: &Path| -> io::Result<Vec<u16>> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "credential path has no file name")
        })?;
        crate::persist_synced::windows_path_z(&parent.join(name))
    };
    let source = wide_child(source)?;
    let destination = wide_child(destination)?;
    // SAFETY: Both pointers address live NUL-terminated path buffers.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn rename_write_through(source: &Path, destination: &Path, _parent: &Path) -> io::Result<()> {
    std::fs::rename(source, destination)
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
