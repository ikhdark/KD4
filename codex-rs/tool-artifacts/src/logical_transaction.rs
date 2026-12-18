//! Write and reconcile logical family transaction markers and bounded sidecars.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;

use crate::{
    LOGICAL_ARTIFACT_METADATA_VERSION, LogicalArtifactMetadata, RawCaptureMetadata,
    configure_no_follow_open, logical_metadata_path, logical_segment_path, logical_transaction_path,
    metadata_is_reparse_point, sync_parent_directory,
};
use crate::artifact_family::remove_logical_artifact_files;
use crate::canonical::metadata::MAX_CANONICAL_METADATA_BYTES;
#[cfg(windows)]
use crate::immutable_snapshot_cache;

const LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES: &[u8] =
    b"KD4_LOGICAL_ARTIFACT_CREATE_TRANSACTION_V1\n";
const LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES: &[u8] =
    b"KD4_LOGICAL_ARTIFACT_ATTACH_TRANSACTION_V1\n";

pub(super) fn begin_logical_artifact_transaction(
    path: &Path,
    preserve_base_segment: bool,
) -> std::io::Result<()> {
    reconcile_logical_artifact_transaction(path)?;
    let transaction_path = logical_transaction_path(path);
    let mut transaction = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&transaction_path)?;
    let write = transaction
        .write_all(if preserve_base_segment {
            LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES
        } else {
            LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES
        })
        .and_then(|()| transaction.sync_all())
        .and_then(|()| sync_parent_directory(&transaction_path));
    if let Err(err) = write {
        drop(transaction);
        let _ = std::fs::remove_file(&transaction_path);
        let _ = sync_parent_directory(&transaction_path);
        return Err(err);
    }
    Ok(())
}

pub(super) fn finish_logical_artifact_transaction(path: &Path) -> std::io::Result<()> {
    let transaction_path = logical_transaction_path(path);
    match std::fs::remove_file(&transaction_path) {
        Ok(()) => sync_parent_directory(&transaction_path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}


pub(super) fn reconcile_logical_artifact_transaction(path: &Path) -> std::io::Result<()> {
    let transaction_path = logical_transaction_path(path);
    let invalid_marker = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "invalid logical artifact transaction marker `{}`",
                transaction_path.display()
            ),
        )
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    let file = match options.open(&transaction_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    let max_marker_bytes = LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES
        .len()
        .max(LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES.len());
    if !metadata.is_file()
        || metadata_is_reparse_point(&metadata)
        || metadata.len() > max_marker_bytes as u64
    {
        return Err(invalid_marker());
    }
    // Validate and read the same object. Bound the read even if another writer
    // grows the marker after its handle metadata was observed.
    let mut transaction_bytes = Vec::with_capacity(max_marker_bytes + 1);
    file.take((max_marker_bytes + 1) as u64)
        .read_to_end(&mut transaction_bytes)?;
    let preserve_base_segment = transaction_bytes == LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES;
    if !preserve_base_segment && transaction_bytes != LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "invalid logical artifact transaction marker `{}`",
                transaction_path.display()
            ),
        ));
    }

    let metadata_bytes = match read_artifact_metadata_bounded(&logical_metadata_path(path)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // A temporarily unreadable committed metadata file is not evidence of
        // an uncommitted family. Preserve every segment for a later recovery.
        Err(error) => return Err(error),
    };
    let metadata_bytes =
        metadata_bytes.filter(|bytes| serde_json::from_slice::<RawCaptureMetadata>(bytes).is_err());
    let metadata = metadata_bytes
        .map(|bytes| -> std::io::Result<LogicalArtifactMetadata> {
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt artifact metadata; preserving family: {error}"),
                )
            })?;
            if value.get("version").and_then(serde_json::Value::as_u64)
                != Some(u64::from(LOGICAL_ARTIFACT_METADATA_VERSION))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported artifact metadata version; preserving family",
                ));
            }
            serde_json::from_value(value).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt artifact metadata; preserving family: {error}"),
                )
            })
        })
        .transpose()?;
    if let Some(metadata) = metadata {
        let retained = metadata
            .segments
            .iter()
            .map(|segment| logical_segment_path(path, segment.index))
            .collect::<BTreeSet<_>>();
        if let Some(directory) = path.parent() {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                let candidate = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let is_segment =
                    name == format!("{stem}.log") || name.starts_with(&format!("{stem}.segment-"));
                if is_segment && !retained.contains(&candidate) {
                    #[cfg(windows)]
                    let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&candidate);
                    match std::fs::remove_file(candidate) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        finish_logical_artifact_transaction(path)
    } else if preserve_base_segment {
        if let Some(directory) = path.parent() {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&format!("{stem}.segment-")) {
                    let candidate = entry.path();
                    #[cfg(windows)]
                    let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&candidate);
                    match std::fs::remove_file(candidate) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        finish_logical_artifact_transaction(path)
    } else {
        remove_logical_artifact_files(path)
    }
}

pub(super) fn read_artifact_metadata_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_CANONICAL_METADATA_BYTES {
        return Err(std::io::Error::other(
            "artifact metadata exceeds its bounded representation",
        ));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(MAX_CANONICAL_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CANONICAL_METADATA_BYTES {
        return Err(std::io::Error::other(
            "artifact metadata grew beyond its bounded representation",
        ));
    }
    Ok(bytes)
}
