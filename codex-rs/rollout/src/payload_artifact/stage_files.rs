//! Owns the private stage file of an unpublished payload until it is reclaimed.

use std::io;
use std::path::Path;

/// Collection is deferred until every authoritative rollout root and publisher
/// participates in retention ownership. Explicit resume paths can live outside
/// the session directories, and older writers do not take the retention lock.
/// Neither a bounded directory scan nor an age cutoff proves a blob is unused.
/// Without explicit home-authoritative cutover, blobs are retained by design. Only
/// abandoned private stage files are reclaimed; returns how many were removed.
pub async fn reclaim_payload_artifacts(home: &Path) -> io::Result<usize> {
    let directory = home.join("rollout-payloads");
    tokio::task::spawn_blocking(move || {
        reclaim_abandoned_payload_stages(&directory, std::time::SystemTime::now())
    })
    .await
    .map_err(io::Error::other)?
}

const PAYLOAD_STAGE_PREFIX: &str = "payload-stage-v1-";

const PAYLOAD_STAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

pub(super) fn payload_stage(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix(PAYLOAD_STAGE_PREFIX)
        .suffix(".pending")
        .tempfile_in(directory)?;
    // Admission precedes the first retained byte. Normal Drop still owns error
    // cleanup; after process death this recognizable, unlocked stage is collectible.
    file.as_file().try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn reclaim_abandoned_payload_stages(
    directory: &Path,
    now: std::time::SystemTime,
) -> io::Result<usize> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tag) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PAYLOAD_STAGE_PREFIX))
            .and_then(|name| name.strip_suffix(".pending"))
        else {
            continue;
        };
        if tag.is_empty() || !tag.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        match reclaim_payload_stage(&entry.path(), now) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            // The publisher or another sweeper can settle this name after
            // enumeration, including before either metadata read or the open.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

fn reclaim_payload_stage(path: &Path, now: std::time::SystemTime) -> io::Result<bool> {
    let old_enough = |modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= PAYLOAD_STAGE_GRACE)
    };
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || !old_enough(metadata.modified()?) {
        return Ok(false);
    }
    let owner = std::fs::File::options().read(true).write(true).open(path)?;
    match owner.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    // Recheck after admission; never remove a fresh/replaced pathname based
    // on the inventory's age. Final CAS objects and legacy anonymous names
    // are deliberately outside this private staging contract.
    let current = std::fs::symlink_metadata(path)?;
    let held = owner.metadata()?;
    if !current.is_file()
        || current.len() != held.len()
        || current.modified()? != held.modified()?
        || current.created().ok() != held.created().ok()
        || !old_enough(current.modified()?)
    {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}
