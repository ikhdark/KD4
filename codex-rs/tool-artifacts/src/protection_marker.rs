//! Owns the marker files that exempt an artifact from eviction.

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use crate::configure_no_follow_open;
use crate::metadata_is_reparse_point;
use std::io::Read;
use std::io::Write;

pub(super) const ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION: &str = "active-tool-history";

pub(super) const ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES: &[u8] = b"KD4_ACTIVE_TOOL_HISTORY_ARTIFACT_V1\n";

pub(super) const DURABLE_RECEIPT_PROTECTION_EXTENSION: &str = "durable-receipt";

pub(super) const DURABLE_RECEIPT_PROTECTION_MARKER_BYTES: &[u8] = b"KD4_DURABLE_RECEIPT_ARTIFACT_V1\n";

#[derive(Clone, Copy)]
pub(super) enum ArtifactProtection {
    ToolHistory,
    DurableReceipt,
}

impl ArtifactProtection {
    pub(super) fn extension(self) -> &'static str {
        match self {
            Self::ToolHistory => ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION,
            Self::DurableReceipt => DURABLE_RECEIPT_PROTECTION_EXTENSION,
        }
    }

    pub(super) fn marker_bytes(self) -> &'static [u8] {
        match self {
            Self::ToolHistory => ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES,
            Self::DurableReceipt => DURABLE_RECEIPT_PROTECTION_MARKER_BYTES,
        }
    }

    pub(super) fn from_extension(extension: Option<&str>) -> Option<Self> {
        match extension? {
            ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION => Some(Self::ToolHistory),
            DURABLE_RECEIPT_PROTECTION_EXTENSION => Some(Self::DurableReceipt),
            _ => None,
        }
    }

    pub(super) fn path(self, artifact_path: &Path) -> PathBuf {
        artifact_path.with_extension(self.extension())
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ToolHistory => "history",
            Self::DurableReceipt => "durable receipt",
        }
    }
}

pub(crate) fn open_protection_marker(marker: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    options.open(marker)
}

pub(crate) fn protection_marker_matches(mut file: File, expected: &[u8]) -> std::io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata_is_reparse_point(&metadata)
        || metadata.len() != expected.len() as u64
    {
        return Ok(false);
    }
    // A short read ending normally is invalid content, not an I/O error.
    let mut bytes = Vec::with_capacity(expected.len());
    (&mut file)
        .take(expected.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes != expected {
        return Ok(false);
    }
    let mut trailing = [0_u8; 1];
    match file.read(&mut trailing) {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(err) => Err(err),
    }
}

fn retention_protection_marker_status(marker: &Path, expected: &[u8]) -> std::io::Result<bool> {
    let matches = match open_protection_marker(marker) {
        Ok(file) => protection_marker_matches(file, expected)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if matches {
        return Ok(true);
    }
    match std::fs::symlink_metadata(marker) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(_) => Err(invalid_protection_marker(marker)),
        Err(err) => Err(err),
    }
}

/// The listing's weaker check of a marker: kind and length without the bytes,
/// so that a scan opens no file per artifact. Eviction verifies the bytes with
/// `artifact_is_protected_blocking` before it removes anything.
pub(crate) fn check_listed_protection_marker(
    marker: &Path,
    metadata: &std::fs::Metadata,
) -> std::io::Result<()> {
    if metadata.is_file()
        && !metadata_is_reparse_point(metadata)
        && ArtifactProtection::from_extension(marker.extension().and_then(|extension| extension.to_str()))
            .is_some_and(|protection| metadata.len() == protection.marker_bytes().len() as u64)
    {
        Ok(())
    } else {
        Err(invalid_protection_marker(marker))
    }
}

fn invalid_protection_marker(marker: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("invalid retention protection marker `{}`", marker.display()),
    )
}

pub(crate) fn active_tool_history_protection_path(artifact_path: &Path) -> PathBuf {
    ArtifactProtection::ToolHistory.path(artifact_path)
}

pub(crate) fn artifact_is_protected_blocking(artifact_path: &Path) -> std::io::Result<bool> {
    for protection in [ArtifactProtection::ToolHistory, ArtifactProtection::DurableReceipt] {
        if retention_protection_marker_status(
            &protection.path(artifact_path),
            protection.marker_bytes(),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn create_new_protection_marker(marker: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(marker);
        return Err(err);
    }
    Ok(())
}
