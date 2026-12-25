//! Owns when spilled hook outputs are deleted.

use std::fs::TryLockError;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use codex_protocol::ThreadId;
use tokio::sync::Mutex;
use tracing::warn;
use uuid::Uuid;

use super::spool_directory::is_direct;
use super::spool_directory::validate_spool_directory;

const MAINTENANCE_FAILED: &str = "hook spool maintenance failed";
const ENTRY_MAINTENANCE_FAILED: &str = "hook spool maintenance entry failed";

const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

static LAST_PRUNE: LazyLock<Arc<Mutex<Option<Instant>>>> = LazyLock::new(Arc::default);

#[derive(Clone, Copy)]
struct SpillRetentionPolicy {
    max_age: Duration,
    active_grace: Duration,
    max_files: usize,
    max_bytes: u64,
}

// These are opportunistic cleanup targets, not admission limits. Quota
// cleanup leaves recent payloads alone, so bursts can exceed either target.
const SPILL_RETENTION_POLICY: SpillRetentionPolicy = SpillRetentionPolicy {
    max_age: Duration::from_secs(7 * 24 * 60 * 60),
    active_grace: Duration::from_secs(60 * 60),
    max_files: 512,
    max_bytes: 64 * 1024 * 1024,
};

struct SpillFile {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

pub(super) fn schedule_prune(root: PathBuf) {
    let Ok(mut last_prune) = Arc::clone(&LAST_PRUNE).try_lock_owned() else {
        return;
    };
    if last_prune.is_some_and(|last| last.elapsed() < PRUNE_INTERVAL) {
        return;
    }
    // Detach from the delivery runtime: shutdown of a one-shot hook caller
    // need not wait for a filesystem sweep.
    if let Err(error) = std::thread::Builder::new()
        .name("hook-spool-prune".into())
        .spawn(move || {
            // Keep the in-process guard for the full pass even if it takes
            // longer than the scheduling interval.
            *last_prune = Some(Instant::now());
            if let Err(error) = prune_crash_leftovers(&root) {
                warn!(target: super::LOG_TARGET, operation = "prune", path = %root.display(), %error, "{MAINTENANCE_FAILED}");
            }
        })
    {
        warn!(target: super::LOG_TARGET, operation = "start prune", %error, "{MAINTENANCE_FAILED}");
    }
}

fn prune_crash_leftovers(root: &Path) -> io::Result<()> {
    validate_spool_directory(root)?;
    let lock_path = root.join(".prune.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.is_file() && is_direct(&metadata) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hook spool maintenance lock is not a direct file",
            ));
        }
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => prune_crash_leftovers_at(root, SPILL_RETENTION_POLICY, SystemTime::now()),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn prune_crash_leftovers_at(
    root: &Path,
    policy: SpillRetentionPolicy,
    now: SystemTime,
) -> io::Result<()> {
    let mut eligible = Vec::new();
    let mut retained_count = 0;
    let mut retained_bytes = 0_u128;

    for entry in fs::read_dir(root)? {
        let Some(entry) = spool_entry("read spool entry", root, entry) else {
            continue;
        };
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| ThreadId::from_string(name).is_ok())
        {
            continue;
        }
        let thread_dir = entry.path();
        let Some(metadata) =
            spool_entry("read thread directory metadata", &thread_dir, entry.metadata())
        else {
            continue;
        };
        if !metadata.is_dir() || !is_direct(&metadata) {
            continue;
        }
        let Some(entries) =
            spool_entry("open thread directory", &thread_dir, fs::read_dir(&thread_dir))
        else {
            continue;
        };
        let mut entries = entries.peekable();
        if entries.peek().is_none() {
            drop(entries);
            if spool_entry("read directory mtime", &thread_dir, metadata.modified())
                .is_some_and(|modified| age_at(now, modified) >= policy.active_grace)
            {
                reclaim_empty_directory(&thread_dir);
            }
            continue;
        }

        for entry in entries {
            let Some(entry) = spool_entry("read thread entry", &thread_dir, entry) else {
                continue;
            };
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("txt")
                || !path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| Uuid::parse_str(name).is_ok())
            {
                continue;
            }
            let Some(metadata) = spool_entry("read payload metadata", &path, entry.metadata()) else {
                continue;
            };
            if !metadata.is_file() || !is_direct(&metadata) {
                continue;
            }
            let Some(modified) = spool_entry("read payload mtime", &path, metadata.modified())
            else {
                continue;
            };
            let age = age_at(now, modified);
            if age <= policy.max_age || !remove_spill_file(&path) {
                let len = metadata.len();
                retained_count += 1;
                retained_bytes += u128::from(len);
                if age >= policy.active_grace {
                    eligible.push(SpillFile { path, modified, len });
                }
            }
        }
    }

    if retained_count <= policy.max_files && retained_bytes <= u128::from(policy.max_bytes) {
        return Ok(());
    }
    eligible.sort_unstable_by_key(|file| file.modified);
    for file in &eligible {
        if retained_count <= policy.max_files && retained_bytes <= u128::from(policy.max_bytes) {
            break;
        }
        if remove_spill_file(&file.path) {
            retained_count -= 1;
            retained_bytes -= u128::from(file.len);
        }
    }

    Ok(())
}

fn reclaim_empty_directory(directory: &Path) {
    // Atomic rmdir either wins before a writer opens its file (the writer
    // retries) or leaves the directory alone. Never recursively delete here.
    match fs::remove_dir(directory) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => {
            warn!(target: super::LOG_TARGET, operation = "remove directory", path = %directory.display(), %error, "{ENTRY_MAINTENANCE_FAILED}");
        }
    }
}

fn spool_entry<T>(operation: &'static str, path: &Path, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            warn!(target: super::LOG_TARGET, operation = operation, path = %path.display(), %error, "{ENTRY_MAINTENANCE_FAILED}");
            None
        }
    }
}

fn age_at(now: SystemTime, modified: SystemTime) -> Duration {
    now.duration_since(modified).unwrap_or_default()
}

pub(super) fn remove_spill_file(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            warn!(target: super::LOG_TARGET, operation = "remove file", path = %path.display(), %error, "hook spool file removal failed");
            false
        }
    }
}
