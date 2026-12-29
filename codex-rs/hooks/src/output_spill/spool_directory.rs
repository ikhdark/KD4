//! Owns the location and safety checks of the hook output spool.

use std::fs::Metadata;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use tracing::warn;

const HOOK_OUTPUTS_DIR: &str = ".codex-hook-outputs";

pub(super) async fn prepare_spool(thread_id: ThreadId) -> io::Result<(PathBuf, PathBuf)> {
    tokio::task::spawn_blocking(move || prepare_spool_directories(thread_id))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .inspect_err(|error| {
            warn!(target: super::LOG_TARGET, operation = "prepare", %thread_id, %error, "{}", super::SPILL_FAILED);
        })
}

fn prepare_spool_directories(thread_id: ThreadId) -> io::Result<(PathBuf, PathBuf)> {
    // Not a shared temp directory, and never swept: issued paths stay valid.
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no absolute hook spool home"))?;
    let root = home.join(HOOK_OUTPUTS_DIR);

    ensure_spool_directory(&root)?;
    let thread_dir = root.join(thread_id.to_string());
    // An old empty directory may disappear between mkdir and validation.
    retry_if_missing(|| ensure_spool_directory(&thread_dir))?;
    Ok((root, thread_dir))
}

pub(super) fn ensure_spool_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => validate_spool_directory(path),
        Err(error) => Err(error),
    }
}

pub(super) fn validate_spool_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !is_direct(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hook spool directory is not a direct directory",
        ));
    }
    Ok(())
}

pub(super) fn is_direct(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    // The profile supplies the inherited ACL. Do not traverse junctions
    // or other reparse points inside it as spool entries.
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

pub(super) fn retry_if_missing<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match operation() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => operation(),
        result => result,
    }
}
