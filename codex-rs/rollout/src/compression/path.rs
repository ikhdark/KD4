//! Physical spelling and lookup for a logical rollout. Prefer plain files during transitions.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use super::path;

/// Parses a rollout file name, returning its plain `.jsonl` name when valid.
pub(crate) fn parse_rollout_file_name(name: &str) -> Option<&str> {
    let name = name.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(name);
    if name.starts_with("rollout-") && name.ends_with(".jsonl") {
        Some(name)
    } else {
        None
    }
}

pub(super) fn compressed_rollout_path(path: &Path) -> PathBuf {
    if is_compressed_rollout_path(path) {
        return path.to_path_buf();
    }
    let mut file_name = path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout.jsonl").to_os_string());
    file_name.push(COMPRESSED_SUFFIX);
    path.with_file_name(file_name)
}

/// Returns the plain `.jsonl` path for a plain or compressed rollout path.
pub fn plain_rollout_path(path: &Path) -> PathBuf {
    let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
        return path.to_path_buf();
    };
    let Some(plain_file_name) = file_name.strip_suffix(COMPRESSED_SUFFIX) else {
        return path.to_path_buf();
    };
    path.with_file_name(plain_file_name)
}

pub(super) fn is_compressed_rollout_path(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.ends_with(".jsonl.zst"))
}

/// Returns the existing rollout path, preferring the plain `.jsonl` file over
/// its `.jsonl.zst` compressed sibling.
pub async fn existing_rollout_path(path: &Path) -> Option<PathBuf> {
    try_existing_rollout_path(path).await.ok().flatten()
}

/// Like [`existing_rollout_path`], but report filesystem errors if neither
/// spelling could be selected rather than treating them as missing.
pub async fn try_existing_rollout_path(path: &Path) -> io::Result<Option<PathBuf>> {
    let plain_path = plain_rollout_path(path);
    let plain_error = match probe_file(tokio::fs::metadata(&plain_path).await) {
        Ok(true) => return Ok(Some(plain_path)),
        result => result.err(),
    };
    let compressed_path = compressed_rollout_path(&plain_path);
    let compressed_probe = probe_file(tokio::fs::metadata(&compressed_path).await);
    select_compressed_path(compressed_path, compressed_probe, plain_error)
}

pub(super) fn try_existing_rollout_path_blocking(path: &Path) -> io::Result<Option<PathBuf>> {
    let plain_path = plain_rollout_path(path);
    let plain_error = match probe_file(std::fs::metadata(&plain_path)) {
        Ok(true) => return Ok(Some(plain_path)),
        result => result.err(),
    };
    let compressed_path = compressed_rollout_path(&plain_path);
    let compressed_probe = probe_file(std::fs::metadata(&compressed_path));
    select_compressed_path(compressed_path, compressed_probe, plain_error)
}

fn probe_file(metadata: io::Result<std::fs::Metadata>) -> io::Result<bool> {
    match metadata {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn select_compressed_path(
    compressed_path: PathBuf,
    compressed_probe: io::Result<bool>,
    plain_error: Option<io::Error>,
) -> io::Result<Option<PathBuf>> {
    match compressed_probe {
        Ok(true) => Ok(Some(compressed_path)),
        Ok(false) => plain_error.map_or(Ok(None), Err),
        Err(error) => Err(plain_error.unwrap_or(error)),
    }
}

pub(super) const COMPRESSED_SUFFIX: &str = ".zst";

/// Returns the modified time for the existing plain or compressed rollout file.
pub(crate) async fn file_modified_time(path: &Path) -> io::Result<Option<time::OffsetDateTime>> {
    let Some(path) = path::existing_rollout_path(path).await else {
        return Ok(None);
    };
    let meta = tokio::fs::metadata(path).await?;
    let modified = meta.modified().ok();
    Ok(modified.map(time::OffsetDateTime::from))
}

/// A discovered rollout file, represented by exactly one physical path.
///
/// This keeps directory walkers from reimplementing the plain/compressed
/// precedence rules. The physical path may point at either `.jsonl` or
/// `.jsonl.zst`, while `plain_file_name` is always the canonical `.jsonl`
/// filename used for timestamp and id parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutFile {
    path: PathBuf,
    plain_file_name: String,
}

impl RolloutFile {
    /// Creates a logical rollout file from a physical path found during discovery.
    ///
    /// Returns `None` for non-rollout names and for compressed siblings hidden by
    /// an existing plain `.jsonl` file, without blocking the executor.
    pub(crate) async fn from_path_async(path: PathBuf) -> Option<Self> {
        let file_name = path.file_name().and_then(OsStr::to_str)?;
        let plain_file_name = parse_rollout_file_name(file_name)?.to_string();
        if path::is_compressed_rollout_path(&path)
            && tokio::fs::try_exists(plain_rollout_path(&path))
                .await
                .unwrap_or(false)
        {
            return None;
        }
        Some(Self {
            path,
            plain_file_name,
        })
    }

    /// Returns the canonical `.jsonl` filename for timestamp and id parsing.
    pub(crate) fn plain_file_name(&self) -> &str {
        self.plain_file_name.as_str()
    }

    /// Returns whether the physical path is the compressed representation.
    pub(crate) fn is_compressed(&self) -> bool {
        path::is_compressed_rollout_path(self.path.as_path())
    }

    /// Consumes the entry and returns the physical path that should be read.
    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }
}

/// Blocking counterpart of [`existing_rollout_path`] for scans already off the executor.
pub(crate) fn existing_rollout_path_blocking(path: &Path) -> Option<PathBuf> {
    path::try_existing_rollout_path_blocking(path).ok().flatten()
}
