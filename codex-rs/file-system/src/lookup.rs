//! Owns batched read-only name lookups, from request limits to result classification.

use std::io;

use codex_utils_path_uri::PathUri;

use super::executor::FileMetadata;

/// Read-only, point-in-time name observations; never permission or revision guards.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FileSystemLookup {
    Canonicalize { path: PathUri },
    FirstRegularFile { candidates: Vec<PathUri> },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FileSystemLookupResult {
    Resolved { path: PathUri },
    Missing,
    Inaccessible { error: String },
    Unsupported { error: String },
    Invalid { error: String },
    Unknown { error: String },
}

impl FileSystemLookupResult {
    pub fn from_result(result: io::Result<Option<PathUri>>) -> Self {
        match result {
            Ok(Some(path)) => Self::Resolved { path },
            Ok(None) => Self::Missing,
            Err(error) => {
                let message = error.to_string();
                match lookup_error_kind(&error) {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Self::Missing,
                    io::ErrorKind::PermissionDenied => Self::Inaccessible { error: message },
                    io::ErrorKind::Unsupported => Self::Unsupported { error: message },
                    io::ErrorKind::InvalidInput => Self::Invalid { error: message },
                    _ => Self::Unknown { error: message },
                }
            }
        }
    }
}

// Wrapping the candidate diagnostic drops raw_os_error. Classify Windows
// sharing denials the same way for individual probes and batch results.
fn lookup_error_kind(error: &io::Error) -> io::ErrorKind {
    if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
        io::ErrorKind::PermissionDenied
    } else {
        error.kind()
    }
}

/// Shared first-match policy for asynchronous and native blocking lookups.
pub fn regular_file_candidate(
    path: &PathUri,
    probe: io::Result<FileMetadata>,
) -> io::Result<Option<FileMetadata>> {
    match probe {
        Ok(metadata) => Ok(metadata.is_file.then_some(metadata)),
        Err(error) => match lookup_error_kind(&error) {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(None),
            kind => Err(io::Error::new(
                kind,
                format!(
                    "unable to inspect candidate {}: {error}",
                    path.inferred_native_path_string()
                ),
            )),
        },
    }
}

/// Correct PATHEXT casing for a non-link match, without changing its parent.
/// Links keep their requested name; canonicalization would name the target.
pub fn stored_file_spelling(candidate: &PathUri, canonical: io::Result<PathUri>) -> PathUri {
    canonical
        .ok()
        .and_then(|canonical| canonical.basename())
        .zip(candidate.basename())
        .filter(|(stored, requested)| stored != requested && stored.eq_ignore_ascii_case(requested))
        .and_then(|(stored, _)| candidate.parent()?.join(&stored).ok())
        .unwrap_or_else(|| candidate.clone())
}

pub fn validate_lookup_batch(requests: &[FileSystemLookup]) -> io::Result<()> {
    let mut probes = 0usize;
    let mut bytes = 0usize;
    for request in requests {
        let paths = match request {
            FileSystemLookup::Canonicalize { path } => std::slice::from_ref(path),
            FileSystemLookup::FirstRegularFile { candidates } => candidates.as_slice(),
        };
        probes = probes.saturating_add(paths.len());
        for path in paths {
            bytes = bytes.saturating_add(path.as_str().len());
        }
    }
    if requests.is_empty() || requests.len() > 32 || probes > 16_384 || bytes > 4 * 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "lookup batches require 1-32 requests, at most 16384 probes and 4 MiB of path text"));
    }
    Ok(())
}
