//! Shared admission for native readers and writers during the patch capture interval.

use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;

const CAPTURE_IN_PROGRESS: &str = "native patch capture is in progress; retry after its owner finishes";
const READ_DURING_CAPTURE: &str = "native patch capture is in progress; this read does not establish that the file is absent";

fn open_capture_lock(parent: &Path) -> io::Result<File> {
    // A short leaf alias can disappear with its long name during capture.
    // Guard the canonical directory, not its potentially absent child.
    // Use fixed FNV-1a, not a Rust-version-dependent DefaultHasher. The
    // 4096 buckets bound the namespace; collisions only cause contention.
    let identity = parent.to_string_lossy().to_lowercase();
    let hash = identity.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    crate::open_patch_lock(&format!("{:03x}", hash & 0xfff))
        .map_err(crate::directory_guard::non_lookup_error)
}

fn lock_error(error: TryLockError, contention: &'static str) -> io::Error {
    match error {
        TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, contention),
        TryLockError::Error(error) => error,
    }
}

/// The mutation owner resolves this parent through its pinned directory handle.
pub(super) fn acquire_for_resolved_parent(parent: &Path) -> io::Result<File> {
    let file = open_capture_lock(parent)?;
    file.try_lock().map_err(|error| lock_error(error, CAPTURE_IN_PROGRESS))?;
    Ok(file)
}

/// Pins native open admission, not a multi-file snapshot. Readers and writers
/// create the same lock before admission, closing the first-writer race.
/// Admission failures fail closed; contention is WouldBlock, not absence.
pub fn guard_patch_read(path: &Path) -> io::Result<Option<File>> {
    let resolved = crate::atomic_write::resolve_symlink_write_paths(path)?;
    // Volume/share roots have no replaceable directory entry. Metadata discovery
    // still needs to inspect them, but there is no parent/name capture to guard.
    if resolved.write_path.is_absolute() && resolved.write_path.parent().is_none() {
        return Ok(None);
    }
    let parent = resolved.write_path.parent().ok_or_else(crate::conditional_mutation::missing_parent)?;
    let parent = match std::fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    guard_read_for_resolved_parent(&parent).map(Some)
}

pub(super) fn guard_read_for_resolved_parent(parent: &Path) -> io::Result<File> {
    let file = open_capture_lock(parent)?;
    file.try_lock_shared().map_err(|error| lock_error(error, READ_DURING_CAPTURE))?;
    Ok(file)
}
