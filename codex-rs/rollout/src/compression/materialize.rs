//! Owns restoring the plain rollout file before an append.

use std::ffi::OsStr;
use std::fs::File;
use std::fs::FileTimes;
use std::fs::Permissions;
use std::io::Write;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::TEMP_SUFFIX;
use super::locks::RolloutAppendLock;
use super::locks::RolloutWriteLock;
use super::locks::lock_rollout_before_append_blocking;
use super::locks::lock_rollout_for_write_blocking;
use super::metrics;
use crate::compression::representation_identity::open_rollout_duplicate;
use crate::compression::representation_identity::remove_owned_rollout_file;
use crate::compression::representation_identity::require_rollout_identity;
use super::path::plain_rollout_path;
use super::path;
use super::representation_identity::reconcile_append_representations;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Acquires the append lock and materializes the canonical plain rollout while
/// compression is excluded. The append guard owns the open handle's residency;
/// the byte guard covers materialization and any subsequent tail repair.
pub(crate) fn lock_rollout_for_append_blocking(
    path: &Path,
) -> io::Result<(PathBuf, RolloutAppendLock, RolloutWriteLock)> {
    let plain_path = plain_rollout_path(path);
    let append_lock = lock_rollout_before_append_blocking(&plain_path)?;
    let write_lock = lock_rollout_for_write_blocking(&plain_path)?;
    let plain_path = materialize_rollout_for_append_locked(plain_path.as_path())?;
    Ok((plain_path, append_lock, write_lock))
}

pub(crate) fn materialize_rollout_for_append_locked(path: &Path) -> io::Result<PathBuf> {
    let plain_path = plain_rollout_path(path);
    let compressed_path = path::compressed_rollout_path(&plain_path);
    if plain_path.try_exists()? {
        reconcile_append_representations(&plain_path, &compressed_path)?;
        metrics::materialize(metrics::Materialization::PlainExists);
        return Ok(plain_path);
    }
    if !compressed_path.try_exists()? {
        metrics::materialize(metrics::Materialization::Missing);
        return Ok(plain_path);
    }

    let temp_path = temp_path_for(plain_path.as_path(), "decompress");
    if let Some(parent) = plain_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let result: io::Result<()> = (|| {
        let input = open_rollout_duplicate(&compressed_path)?;
        require_rollout_identity(&input)?;
        let compressed_metadata = input.metadata()?;
        let modified = compressed_metadata.modified()?;
        let permissions = compressed_metadata.permissions();
        {
            let mut decoder = zstd::stream::read::Decoder::new(&input)?;
            let mut output = create_file_with_permissions(temp_path.as_path(), &permissions)?;
            io::copy(&mut decoder, &mut output)?;
            output.flush()?;
            output.set_times(FileTimes::new().set_modified(modified))?;
            output.sync_all()?;
        }
        let published_plain = match std::fs::hard_link(&temp_path, &plain_path) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
            Err(_) => persist_temp_file_noclobber(&temp_path, &plain_path)?,
        };
        let _ = std::fs::remove_file(&temp_path);
        if published_plain {
            remove_owned_rollout_file(&compressed_path, &input)
        } else {
            reconcile_append_representations(&plain_path, &compressed_path)
        }
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(temp_path.as_path());
        if err.kind() == io::ErrorKind::NotFound && plain_path.exists() {
            reconcile_append_representations(&plain_path, &compressed_path)?;
            metrics::materialize(metrics::Materialization::MaterializedConcurrently);
            return Ok(plain_path);
        }
        metrics::materialize(metrics::Materialization::Failed);
        tracing::warn!(target: super::LOG_TARGET, path = %plain_path.display(), error = %err, "rollout materialization failed");
        return Err(err);
    }
    metrics::materialize(metrics::Materialization::Decompressed);
    Ok(plain_path)
}

fn persist_temp_file_noclobber(temp_path: &Path, destination: &Path) -> io::Result<bool> {
    let temp_path = tempfile::TempPath::try_from_path(temp_path)?;
    match temp_path.persist_noclobber(destination) {
        Ok(()) => Ok(true),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.error),
    }
}

fn create_file_with_permissions(path: &Path, permissions: &Permissions) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.set_permissions(permissions.clone())?;
    Ok(file)
}

fn temp_path_for(path: &Path, operation: &str) -> PathBuf {
    let mut file_name = path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    file_name.push(format!(
        ".{operation}.{}.{counter}{TEMP_SUFFIX}",
        std::process::id()
    ));
    path.with_file_name(file_name)
}
