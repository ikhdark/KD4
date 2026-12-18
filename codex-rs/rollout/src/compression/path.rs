//! Physical spelling and lookup for a logical rollout. Prefer plain files during transitions.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use super::COMPRESSED_SUFFIX;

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
