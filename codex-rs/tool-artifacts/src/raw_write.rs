//! Locked raw output creation, replacement and capture metadata.
use std::fs::File;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncWriteExt;

#[cfg(unix)]
use crate::configure_no_follow_open;
use crate::LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES;
use crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
use crate::RawOutputArtifact;
use crate::ToolOutputArtifactId;
use crate::acquire_artifact_residency;
use crate::defer_artifact_sync;
use crate::logical_metadata_path;
use crate::retire_pending_artifact_sync;
use crate::run_blocking_artifact_io;
use crate::retention::{
    enforce_retention, enforce_retention_after_observation, enforce_retention_after_upsert,
};
use crate::retention::index::{
    RetentionIndexToken, capture_retention_token_async, reject_stale_delta,
};
use serde::Deserialize;
use serde::Serialize;

const RAW_OUTPUT_WRITE_CHUNK_BYTES: usize = 2 * 1024 * 1024;

fn flush_error(path: &Path, err: std::io::Error) -> String {
    format!("failed to flush `{}`: {err}", path.display())
}

fn capture_status_error(error: std::io::Error) -> String {
    format!("failed to persist raw capture status: {error}")
}

const LOCKED_FILE_IS_OWNED: &str = "locked output file ownership";

// A duplicated handle can share its lock with the retained artifact handle.
// Keep explicit unlock ownership until the async caller accepts the worker result.
struct LockedOutputFile(Option<File>);

impl LockedOutputFile {
    #[expect(
        clippy::expect_used,
        reason = "The owned handle is initialized once and taken only while consuming this wrapper"
    )]
    fn into_file(mut self) -> File {
        self.0.take().expect(LOCKED_FILE_IS_OWNED)
    }
}

impl Drop for LockedOutputFile {
    fn drop(&mut self) {
        if let Some(file) = self.0.as_ref() {
            let _ = file.unlock();
        }
    }
}

async fn lock_output_file(file: tokio::fs::File) -> std::io::Result<tokio::fs::File> {
    let file = file.into_std().await;
    let file = run_blocking_artifact_io(move || {
        file.try_lock()?;
        let file = LockedOutputFile(Some(file));
        Ok(file)
    })
    .await?;
    Ok(tokio::fs::File::from_std(file.into_file()))
}

#[expect(
    clippy::expect_used,
    reason = "The wrapper is initialized with this handle and consumed only after unlocking"
)]
async fn unlock_output_file(file: tokio::fs::File) -> std::io::Result<()> {
    let file = LockedOutputFile(Some(file.into_std().await));
    run_blocking_artifact_io(move || {
        let result = file
            .0
            .as_ref()
            .expect(LOCKED_FILE_IS_OWNED)
            .unlock();
        if result.is_ok() {
            drop(file.into_file());
        }
        result
    })
    .await
}

#[cfg(windows)]
fn reopen_artifact_for_replacement(handle: &File) -> std::io::Result<File> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
    use windows_sys::Win32::Storage::FileSystem::ReOpenFile;

    // Reopen the pinned object, not its potentially rebound pathname. Unlike
    // DuplicateHandle, this gives the writer its own cursor and lock owner.
    // SAFETY: the borrowed File keeps the input handle live during this call.
    let reopened = unsafe {
        ReOpenFile(
            handle.as_raw_handle(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if reopened == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a newly owned, non-invalid file handle.
    Ok(unsafe { File::from_raw_handle(reopened) })
}

#[cfg(unix)]
fn reopen_artifact_for_replacement(handle: &File, path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    configure_no_follow_open(&mut options);
    let reopened = options.open(path)?;
    let original = handle.metadata()?;
    let observed = reopened.metadata()?;
    if !observed.is_file() || original.dev() != observed.dev() || original.ino() != observed.ino() {
        return Err(std::io::Error::other("artifact path no longer names the retained file"));
    }
    Ok(reopened)
}

async fn lock_artifact_handle(handle: &Arc<File>, _path: &Path) -> std::io::Result<tokio::fs::File> {
    let handle = Arc::clone(handle);
    #[cfg(unix)]
    let path = _path.to_path_buf();
    let locked = run_blocking_artifact_io(move || {
        #[cfg(windows)]
        let file = reopen_artifact_for_replacement(&handle)?;
        #[cfg(unix)]
        let file = reopen_artifact_for_replacement(&handle, &path)?;
        #[cfg(not(any(windows, unix)))]
        let file = handle.try_clone()?;
        file.try_lock()?;
        let mut locked = LockedOutputFile(Some(file));
        if let Some(file) = locked.0.as_mut() {
            file.seek(SeekFrom::Start(0))?;
        }
        Ok(locked)
    })
    .await?;
    Ok(tokio::fs::File::from_std(locked.into_file()))
}

async fn unlock_created_output_file(file: File) -> std::io::Result<File> {
    run_blocking_artifact_io(move || {
        file.unlock()?;
        Ok(file)
    })
    .await
}

// Use one bounded staging buffer in place of Tokio File's write buffer:
// borrowed output is copied once, and its write and hash share that copy.
// The lock and any residency lease also stay with the worker if the async
// caller stops waiting for a write in progress.
async fn write_raw_output_with_hash(
    file: tokio::fs::File,
    retained: &[u8],
    residency: Option<Arc<File>>,
) -> std::io::Result<(tokio::fs::File, String)> {
    struct RawWrite {
        file: LockedOutputFile,
        _residency: Option<Arc<File>>,
        buffer: Vec<u8>,
        digest: Sha256,
    }

    let mut write = RawWrite {
        file: LockedOutputFile(Some(file.into_std().await)),
        _residency: residency,
        buffer: Vec::with_capacity(retained.len().min(RAW_OUTPUT_WRITE_CHUNK_BYTES)),
        digest: Sha256::new(),
    };
    let mut chunks = retained.chunks(RAW_OUTPUT_WRITE_CHUNK_BYTES).peekable();
    loop {
        write.buffer.clear();
        if let Some(chunk) = chunks.next() {
            write.buffer.extend_from_slice(chunk);
        }
        let last = chunks.peek().is_none();
        let (next_write, sha256) = run_blocking_artifact_io(move || {
            let file = write
                .file
                .0
                .as_mut()
                .ok_or_else(|| std::io::Error::other("raw output writer lost its file"))?;
            if !write.buffer.is_empty() {
                file.write_all(&write.buffer)?;
                write.digest.update(&write.buffer);
            }
            let sha256 = last.then(|| hex::encode(std::mem::take(&mut write.digest).finalize()));
            Ok((write, sha256))
        })
        .await?;
        if let Some(sha256) = sha256 {
            return Ok((tokio::fs::File::from_std(next_write.file.into_file()), sha256));
        }
        write = next_write;
    }
}

pub async fn create_raw_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    output: &[u8],
) -> RawOutputArtifact {
    create_raw_output_artifact_inner(codex_home, thread_id, output, true).await
}

async fn create_raw_output_artifact_inner(
    codex_home: &Path,
    thread_id: &str,
    output: &[u8],
    durable: bool,
) -> RawOutputArtifact {
    let directory = codex_home.join("tool-output").join(thread_id);
    let residency = match acquire_artifact_residency(codex_home, thread_id).await {
        Ok(owner) => owner,
        Err(error) => {
            return RawOutputArtifact::unavailable(format!(
                "artifact residency is unavailable: {error}"
            ));
        }
    };
    if let Err(err) = tokio::fs::create_dir_all(&directory).await {
        return RawOutputArtifact::unavailable(crate::artifact_creation_error(&directory, err));
    }
    let retention_token = match capture_retention_token_async(&directory).await {
        Ok(token) => token,
        Err(error) => {
            return RawOutputArtifact::unavailable(format!(
                "failed to prepare `{}` for creation: {error}",
                directory.display()
            ));
        }
    };

    let id = ToolOutputArtifactId::new();
    let path = directory.join(format!("{id}.log"));
    let retained = &output[..output.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
    let truncated = retained.len() != output.len();
    match tokio::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .await
    {
        Ok(file) => {
            let file = match lock_output_file(file).await {
                Ok(file) => file,
                Err(err) => {
                    return failed_with_owned_path(
                        path.clone(),
                        0,
                        format!("failed to lock `{}` for creation: {err}", path.display()),
                        Some(&retention_token),
                    )
                    .await;
                }
            };
            let (mut file, retained_sha256) =
                match write_raw_output_with_hash(file, retained, Some(Arc::clone(&residency))).await
                {
                    Ok(written) => written,
                    Err(err) => {
                        return failed_with_owned_path(
                            path.clone(),
                            0,
                            format!("failed to write `{}`: {err}", path.display()),
                            Some(&retention_token),
                        )
                        .await;
                    }
                };
            if let Err(err) = file.flush().await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    flush_error(&path, err),
                    Some(&retention_token),
                )
                .await;
            }
            if durable
                && let Err(error) = write_raw_capture_metadata(
                    &path,
                    Some(id),
                    retained.len() as u64,
                    !truncated,
                    retained_sha256,
                )
                .await
            {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    capture_status_error(error),
                    Some(&retention_token),
                )
                .await;
            }
            let file = file.into_std().await;
            let file = match unlock_created_output_file(file).await {
                Ok(file) => file,
                Err(err) => {
                    return failed_with_owned_path(
                        path.clone(),
                        retained.len() as u64,
                        format!(
                            "failed to unlock `{}` after creation: {err}",
                            path.display()
                        ),
                        Some(&retention_token),
                    )
                    .await;
                }
            };
            let handle = Arc::new(file);
            // Lazy creation can be published before the writer's optional finish.
            defer_artifact_sync(&path);
            enforce_retention_after_upsert(
                &directory,
                &path,
                &retention_token,
            )
            .await;
            RawOutputArtifact::Stored {
                id,
                path,
                bytes: retained.len() as u64,
                truncated,
                handle,
                finalized: durable,
                ceiling_gap: None,
            }
        }
        Err(err) => {
            enforce_retention_after_observation(&directory, &path, &retention_token).await;
            RawOutputArtifact::unavailable(crate::artifact_creation_error(&path, err))
        }
    }
}

async fn invalidate_raw_capture_metadata(path: &Path) -> std::io::Result<()> {
    // The directory entry is part of this data generation even if a later
    // replacement write fails before publishing a new status sidecar.
    defer_artifact_sync(path);
    let metadata_path = logical_metadata_path(path);
    match tokio::fs::remove_file(&metadata_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Callers hold the base log's exclusive lock, so this removal is
    // owner-confirmed: retire the obsolete sidecar's durability obligation
    // (the base log entry above covers the directory). A stale entry would
    // fail every later barrier with NotFound if no replacement is published.
    retire_pending_artifact_sync(&metadata_path);
    Ok(())
}

// Call only while holding the base log's exclusive lock. Invalidate before
// mutation, so cancellation or a partial status write can never retain true.
async fn write_raw_capture_metadata(
    path: &Path,
    id: Option<ToolOutputArtifactId>,
    retained_bytes: u64,
    capture_complete: bool,
    retained_sha256: String,
) -> std::io::Result<u64> {
    let id = id.ok_or_else(|| std::io::Error::other("raw capture has no artifact identity"))?;
    let bytes = serde_json::to_vec(&RawCaptureMetadata {
        raw_capture_version: 2,
        artifact_id: id.to_string(),
        retained_bytes,
        capture_complete,
        retained_sha256: Some(retained_sha256),
    })
    .map_err(std::io::Error::other)?;
    let metadata_path = logical_metadata_path(path);
    run_blocking_artifact_io(move || {
        codex_file_system::write_bytes_atomically_without_sync(&metadata_path, &bytes)?;
        defer_artifact_sync(&metadata_path);
        Ok(bytes.len() as u64)
    })
    .await
}

pub async fn replace_raw_output_artifact(
    artifact: &RawOutputArtifact,
    output: &[u8],
) -> RawOutputArtifact {
    if let RawOutputArtifact::Pending {
        codex_home,
        thread_id,
        ..
    } = artifact
    {
        return if output.len() > LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES {
            create_raw_output_artifact(codex_home, thread_id, output).await
        } else {
            artifact.clone()
        };
    }
    let RawOutputArtifact::Stored {
        id,
        path,
        bytes,
        handle,
        ..
    } = artifact
    else {
        return artifact.clone();
    };
    let retention_token = match capture_retention_token_async(
        path.parent().unwrap_or_else(|| Path::new(".")),
    )
    .await
    {
        Ok(token) => token,
        Err(error) => {
            return failed_with_owned_path(
                path.clone(),
                *bytes,
                format!(
                    "failed to prepare `{}` for replacement: {error}",
                    path.display()
                ),
                None,
            )
            .await;
        }
    };

    match lock_artifact_handle(handle, path).await {
        Ok(file) => {
            let retained = &output[..output.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
            let truncated = retained.len() != output.len();
            if let Err(error) = invalidate_raw_capture_metadata(path).await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    *bytes,
                    format!("failed to invalidate raw capture status: {error}"),
                    Some(&retention_token),
                )
                .await;
            }
            // Replacement is a new data generation even after an earlier
            // successful barrier. Retain it before the first mutating await.
            defer_artifact_sync(path);
            if let Err(err) = file.set_len(0).await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    *bytes,
                    format!(
                        "failed to truncate `{}` for replacement: {err}",
                        path.display()
                    ),
                    Some(&retention_token),
                )
                .await;
            }
            let (mut file, retained_sha256) =
                match write_raw_output_with_hash(file, retained, None).await {
                    Ok(written) => written,
                    Err(err) => {
                        return failed_with_owned_path(
                            path.clone(),
                            0,
                            format!("failed to replace `{}`: {err}", path.display()),
                            Some(&retention_token),
                        )
                        .await;
                    }
                };
            if let Err(err) = file.flush().await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    flush_error(path, err),
                    Some(&retention_token),
                )
                .await;
            }
            if let Err(error) = write_raw_capture_metadata(
                path,
                Some(*id),
                retained.len() as u64,
                !truncated,
                retained_sha256,
            )
            .await
            {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    capture_status_error(error),
                    Some(&retention_token),
                )
                .await;
            }
            if let Err(err) = unlock_output_file(file).await {
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!(
                        "failed to unlock `{}` after replacement: {err}",
                        path.display()
                    ),
                    Some(&retention_token),
                )
                .await;
            }
            enforce_retention_after_upsert(
                path.parent().unwrap_or_else(|| Path::new(".")),
                path,
                &retention_token,
            )
            .await;
            RawOutputArtifact::Stored {
                id: *id,
                path: path.clone(),
                bytes: retained.len() as u64,
                truncated,
                handle: handle.clone(),
                finalized: true,
                ceiling_gap: None,
            }
        }
        Err(err) => {
            failed_with_owned_path(
                path.clone(),
                *bytes,
                format!("failed to open and lock `{}` for replacement: {err}", path.display()),
                Some(&retention_token),
            )
            .await
        }
    }
}

async fn failed_with_owned_path(
    path: PathBuf,
    fallback_bytes: u64,
    message: String,
    retention_token: Option<&RetentionIndexToken>,
) -> RawOutputArtifact {
    let bytes = tokio::fs::metadata(&path)
        .await
        .map_or(fallback_bytes, |metadata| metadata.len());
    if let Some(retention_token) = retention_token {
        reject_stale_delta(retention_token);
    }
    enforce_retention(path.parent().unwrap_or_else(|| Path::new(".")), &path).await;
    RawOutputArtifact::Failed {
        id: artifact_id_from_path(&path),
        message,
        owned_path: Some(path),
        bytes,
    }
}

fn artifact_id_from_path(path: &Path) -> Option<ToolOutputArtifactId> {
    path.file_stem()?.to_str()?.parse().ok()
}

// A compact variant of the existing metadata sidecar. No stream reread/hash or
// second retention object is needed just to preserve final capture status.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawCaptureMetadata {
    pub(crate) raw_capture_version: u8,
    pub(crate) artifact_id: String,
    pub(crate) retained_bytes: u64,
    pub(crate) capture_complete: bool,
    #[serde(default)]
    pub(crate) retained_sha256: Option<String>,
}

pub(super) fn artifact_creation_error(path: &Path, err: std::io::Error) -> String {
    format!("failed to create `{}`: {err}", path.display())
}
