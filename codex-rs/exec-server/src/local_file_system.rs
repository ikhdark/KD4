//! The local filesystem and what its operations share: cancellable blocking work, metadata and capped reads.

mod directory_entries;
mod directory_page;
mod mutations;
mod operations;
mod patch_parents_lease;
mod snapshot;
mod walk;

pub use snapshot::FILE_CHANGED_DURING_RANGE_READ;

use codex_file_system::FileSystemDiscoveryIdentity;
use codex_file_system::NativeFileIdentity;
use codex_file_system::native_file_identity;
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::io;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::ExecutorFileSystem;
use crate::FileMetadata;
use directory_entries::directory_entry;
use directory_entries::directory_entry_metadata;
use directory_entries::read_directory_sync;
use patch_parents_lease::LocalPatchParentsLease;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn file_too_large_error(max_bytes: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("file is too large to read: {max_bytes}-byte read response limit"),
    )
}

pub static LOCAL_FS: LazyLock<Arc<dyn ExecutorFileSystem>> =
    LazyLock::new(|| -> Arc<dyn ExecutorFileSystem> { Arc::new(LocalFileSystem::default()) });

/// The local disk. Every operation runs with the access of this process.
#[derive(Clone, Default)]
pub struct LocalFileSystem {
    discovery_identity: FileSystemDiscoveryIdentity,
}

/// Keep the drop guard in the awaiting task: dropping a caller stops queued work
/// before it starts, and running work at its next cooperative checkpoint.
async fn run_cancellable_file_system_task<T: Send + 'static>(
    work: impl FnOnce(CancellationToken) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        check_file_system_cancelled(&cancel)?;
        work(cancel)
    })
    .await
    .map_err(io::Error::other)?
}

fn check_file_system_cancelled(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem operation cancelled",
        ));
    }
    Ok(())
}

fn metadata_following_links(path: &Path) -> io::Result<(std::fs::Metadata, bool)> {
    let _capture = codex_file_system::guard_patch_read(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_symlink() {
        return Ok((metadata, false));
    }

    // Preserve a known link entry when only its target is absent. Other
    // target errors (notably permission/cycle errors) remain errors.
    match std::fs::metadata(path) {
        Ok(metadata) => Ok((metadata, true)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((metadata, true)),
        Err(error) => Err(error),
    }
}

fn file_metadata(metadata: &std::fs::Metadata, is_symlink: bool) -> FileMetadata {
    FileMetadata {
        is_directory: metadata.is_dir(),
        is_file: metadata.is_file(),
        is_symlink,
        size: metadata.len(),
        created_at_ms: metadata.created().ok().map_or(0, system_time_to_unix_ms),
        modified_at_ms: metadata.modified().ok().map_or(0, system_time_to_unix_ms),
    }
}

pub(crate) async fn read_file_payload_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if metadata_len > max_bytes {
        return Err(file_too_large_error(max_bytes));
    }
    let mut bytes = Vec::with_capacity(metadata_len as usize);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > max_bytes {
        return Err(file_too_large_error(max_bytes));
    }
    Ok(bytes)
}

fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    let millis = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i128,
        Err(error) => -(error.duration().as_millis() as i128),
    };
    millis.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}
