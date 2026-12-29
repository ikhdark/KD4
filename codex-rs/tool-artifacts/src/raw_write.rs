//! Locked raw output creation and capture metadata.
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncWriteExt;

use crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
use crate::RawOutputArtifact;
use crate::ToolOutputArtifactId;
use crate::acquire_artifact_residency;
use crate::defer_artifact_sync;
use crate::logical_metadata_path;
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
    residency: Arc<File>,
) -> std::io::Result<(tokio::fs::File, String)> {
    struct RawWrite {
        file: LockedOutputFile,
        _residency: Arc<File>,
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
                        &retention_token,
                    )
                    .await;
                }
            };
            let (mut file, retained_sha256) =
                match write_raw_output_with_hash(file, retained, Arc::clone(&residency)).await
                {
                    Ok(written) => written,
                    Err(err) => {
                        return failed_with_owned_path(
                            path.clone(),
                            0,
                            format!("failed to write `{}`: {err}", path.display()),
                            &retention_token,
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
                    &retention_token,
                )
                .await;
            }
            if let Err(error) = write_raw_capture_metadata(
                &path,
                id,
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
                    &retention_token,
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
                        &retention_token,
                    )
                    .await;
                }
            };
            let handle = Arc::new(file);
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
                finalized: true,
                ceiling_gap: None,
            }
        }
        Err(err) => {
            enforce_retention_after_observation(&directory, &path, &retention_token).await;
            RawOutputArtifact::unavailable(crate::artifact_creation_error(&path, err))
        }
    }
}

// Call only while holding the base log's exclusive lock. Invalidate before
// mutation, so cancellation or a partial status write can never retain true.
async fn write_raw_capture_metadata(
    path: &Path,
    id: ToolOutputArtifactId,
    retained_bytes: u64,
    capture_complete: bool,
    retained_sha256: String,
) -> std::io::Result<u64> {
    let bytes = serde_json::to_vec(&RawCaptureMetadata {
        raw_capture_version: RAW_CAPTURE_METADATA_VERSION,
        artifact_id: id.to_string(),
        retained_bytes,
        capture_complete,
        retained_sha256,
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

async fn failed_with_owned_path(
    path: PathBuf,
    fallback_bytes: u64,
    message: String,
    retention_token: &RetentionIndexToken,
) -> RawOutputArtifact {
    let bytes = tokio::fs::metadata(&path)
        .await
        .map_or(fallback_bytes, |metadata| metadata.len());
    reject_stale_delta(retention_token);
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

pub(super) const RAW_CAPTURE_METADATA_VERSION: u8 = 2;

// A compact variant of the existing metadata sidecar. No stream reread/hash or
// second retention object is needed just to preserve final capture status.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawCaptureMetadata {
    pub(crate) raw_capture_version: u8,
    pub(crate) artifact_id: String,
    pub(crate) retained_bytes: u64,
    pub(crate) capture_complete: bool,
    pub(crate) retained_sha256: String,
}

pub(super) fn artifact_creation_error(path: &Path, err: std::io::Error) -> String {
    format!("failed to create `{}`: {err}", path.display())
}
