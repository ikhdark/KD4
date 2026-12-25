//! Owns the lock between payload publishers and the collector.

use std::io;
use std::path::Path;

use super::root;

pub(super) const YIELD_SIGNAL: &str = ".retention-yield";

pub(crate) fn request_collection_yield(directory: &Path) {
    let _ = std::fs::File::create_new(directory.join(YIELD_SIGNAL));
}

fn publication_file(directory: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(directory)?;
    std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".retention.lock"))
}

// Maintenance cannot rely on an earlier policy probe: retention can become
// active during compression. Skip rather than preempt a running inventory.
pub(crate) fn try_lock_compression(path: &Path) -> io::Result<Option<std::fs::File>> {
    let file = publication_file(&root(path))?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Held from opening an append owner through its last reference publication.
/// Ordering: retention, physical append/compression lock, append transaction.
pub(crate) fn lock_publication(path: &Path) -> io::Result<std::fs::File> {
    let directory = root(path);
    let file = publication_file(&directory)?;
    match file.try_lock_shared() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Do not leave a foreground writer behind a multi-GiB inventory.
            request_collection_yield(&directory);
            file.lock_shared()?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(file)
}
