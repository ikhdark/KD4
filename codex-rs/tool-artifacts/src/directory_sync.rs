//! Owns the best-effort durability of a directory entry.

#[cfg(not(windows))]
use std::fs::File;
use std::path::Path;

pub(super) fn sync_parent_directory(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let result = sync_directory(parent);
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
pub(super) fn sync_directory(_path: &Path) -> std::io::Result<()> {
    // FlushFileBuffers does not support ordinary read-only directory handles.
    // Previously this always-failing open/flush was masked by the caller. File
    // data is synced at the barrier; Windows directory durability is best effort.
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path).and_then(|directory| directory.sync_all())
}
