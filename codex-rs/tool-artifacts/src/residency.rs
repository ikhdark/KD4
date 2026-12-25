//! Owns the evidence that a thread still uses its artifact directory.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use codex_file_system::write_bytes_atomically;

use crate::remaining_admission_time;
use crate::run_blocking_artifact_io;

pub fn artifact_residency_file(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
) -> std::io::Result<File> {
    artifact_residency_file_with_deadline(home, thread_id, exclusive, None)
}

fn artifact_residency_file_with_deadline(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<File> {
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let directory = home.join("tool-output-residency");
    std::fs::create_dir_all(&directory)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(format!("{thread_id}.lock")))?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .map_err(std::io::Error::from)?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    Ok(file)
}

pub async fn acquire_artifact_residency(
    home: &Path,
    thread_id: &str,
) -> std::io::Result<Arc<File>> {
    let home = home.to_path_buf();
    let thread_id = thread_id.to_string();
    run_blocking_artifact_io(move || {
        artifact_residency_file(&home, &thread_id, false).map(Arc::new)
    })
    .await
}

pub async fn retain_external_rollout_ownership(
    home: &Path,
    thread_id: &str,
    path: &Path,
) -> std::io::Result<()> {
    let roots = [
        home.join(codex_rollout::SESSIONS_SUBDIR),
        home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR),
    ];
    // Newly allocated managed rollouts may not have a file or directory yet.
    if roots.iter().any(|root| path.starts_with(root))
        && !path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Ok(());
    }
    let marker = home
        .join("tool-output-residency")
        .join(format!("{thread_id}.external-rollout"));
    let path = path.to_path_buf();
    run_blocking_artifact_io(move || {
        // A resumed rollout can use a canonical Windows path (including
        // verbatim prefixes) even when the configured home uses DOS spelling.
        // Compare parents because the plain rollout may be materialized lazily.
        if let Some(parent) = path.parent()
            && let Ok(parent) = parent.canonicalize()
            && roots.iter().any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| parent.starts_with(root))
            })
        {
            return Ok(());
        }
        // An unresolvable path does not prove home-local ownership.
        let bytes = serde_json::to_vec(&path).map_err(std::io::Error::other)?;
        write_bytes_atomically(&marker, &bytes)
    })
    .await
}
