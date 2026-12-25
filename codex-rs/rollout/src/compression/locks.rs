//! Owns the per-rollout lock files that exclude appenders from compressors.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use super::path::plain_rollout_path;
use super::path;

/// Shared per-rollout lock held while an append handle remains open.
///
/// Compression takes the corresponding exclusive lock before inspecting or
/// replacing either physical representation.
pub(crate) struct RolloutAppendLock {
    _file: File,
}

/// Exclusive per-rollout lock held only while an append transaction can mutate the plain file.
pub(crate) struct RolloutWriteLock {
    _file: File,
}

/// Reserve the representation without materializing or repairing source bytes.
pub(crate) fn lock_rollout_before_append_blocking(path: &Path) -> io::Result<RolloutAppendLock> {
    let lock_file = open_rollout_lock_file(plain_rollout_path(path).as_path())?;
    lock_file.lock_shared()?;
    Ok(RolloutAppendLock { _file: lock_file })
}

pub(crate) fn lock_rollout_for_write_blocking(path: &Path) -> io::Result<RolloutWriteLock> {
    let lock_file = open_rollout_write_lock_file(plain_rollout_path(path).as_path())?;
    lock_file.lock()?;
    Ok(RolloutWriteLock { _file: lock_file })
}

pub(super) fn try_lock_rollout_for_compression(path: &Path) -> io::Result<Option<File>> {
    let lock_file = open_rollout_lock_file(plain_rollout_path(path).as_path())?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Exclude append handles and compression before discovering representations.
/// Maintenance is nonblocking to avoid waiting on a live writer it must stop first.
pub fn try_lock_rollout_for_maintenance(path: &Path) -> io::Result<File> {
    try_lock_rollout_for_compression(path)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "rollout has a live writer or compressor",
        )
    })
}

/// Opens the existing representation and byte-write lease names without
/// taking either lock. SQLite callers prepare these outside the transaction.
pub(crate) fn prepare_rollout_source_fence(path: &Path) -> io::Result<(File, File)> {
    Ok((open_rollout_lock_file(path)?, open_rollout_write_lock_file(path)?))
}

pub(super) fn open_rollout_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file(rollout_lock_path(path, "lock").as_path())
}

fn open_rollout_write_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file(rollout_lock_path(path, "write.lock").as_path())
}

pub(super) fn open_lock_file(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);

    #[cfg(windows)]
    for _ in 0..3 {
        match options.open(lock_path) {
            // An orphan-lock cleanup briefly holds a no-sharing delete handle.
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 303)) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
    options.open(lock_path)
}

#[cfg(windows)]
pub(super) fn cleanup_orphan_rollout_lock(lock_path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let Some(name) = lock_path.file_name().and_then(OsStr::to_str) else {
        return Ok(false);
    };
    let Some(plain_name) = name
        .strip_prefix('.')
        .and_then(|name| {
            name.strip_suffix(".write.lock")
                .or_else(|| name.strip_suffix(".lock"))
        })
        .filter(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
    else {
        return Ok(false);
    };
    let plain_path = lock_path.with_file_name(plain_name);
    if plain_path.exists() || path::compressed_rollout_path(&plain_path).exists() {
        return Ok(false);
    }
    let metadata = std::fs::symlink_metadata(lock_path)?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Ok(false);
    }
    // Windows denies this open while *any* read/write handle exists, even
    // one waiting for an OS lock. Delete-on-close excludes new opens until the
    // name is removed. Never unlink POSIX lock inodes: waiters may still own them.
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    match std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(lock_path)
    {
        Ok(file) => {
            drop(file);
            Ok(true)
        }
        Err(error) if matches!(error.raw_os_error(), Some(2 | 5 | 32 | 303)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn rollout_lock_path(path: &Path, suffix: &str) -> PathBuf {
    let plain_path = plain_rollout_path(path);
    let file_name = plain_path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    plain_path.with_file_name(format!(".{}.{suffix}", file_name.to_string_lossy()))
}
