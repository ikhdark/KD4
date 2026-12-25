//! Owns the sidecar lock that serializes writers of one file.

use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use super::symlink_target::SymlinkWritePaths;
use super::symlink_target::resolve_symlink_write_paths;

const TARGET_CHANGED: &str = "write target changed while acquiring its persistence lock; retry the edit";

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
            TARGET_CHANGED,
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
