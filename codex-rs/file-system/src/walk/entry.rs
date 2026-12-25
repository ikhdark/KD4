//! Owns what one directory read reports to a walk about an entry.

use codex_utils_path_uri::PathUri;

use crate::executor::FileMetadata;

/// Walk classification captured by the enumerating backend, when available.
/// This is an observation, not a stable snapshot or an authorization decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalkDirectoryEntry {
    Entry {
        file_name: String,
        metadata: Option<WalkEntryMetadata>,
    },
    /// Exceptional locators are boxed so ordinary batches retain their size.
    NativeEntry(Box<NativeWalkDirectoryEntry>),
    /// An enumeration failure with its exact operational child identity.
    Error { path: PathUri, message: String },
    /// Display-only detail; it must never be joined or probed as a native path.
    UnrepresentableName { escaped_name: String },
}

/// A native child whose operational identity cannot be reconstructed from a
/// Unicode basename and its parent URI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeWalkDirectoryEntry {
    pub path: PathUri,
    /// Display-only when `name_is_lossless` is false.
    pub file_name: String,
    pub name_is_lossless: bool,
    pub metadata: Option<WalkEntryMetadata>,
}

impl WalkDirectoryEntry {
    pub(super) fn sort_name(&self) -> &str {
        match self {
            Self::Entry { file_name, .. } => file_name,
            Self::NativeEntry(entry) => &entry.file_name,
            Self::Error { path, .. } => path.as_str(),
            Self::UnrepresentableName { escaped_name } => escaped_name,
        }
    }
}

/// Classification is always retained; optional details are boxed so ordinary
/// walks do not allocate or retain full metadata for every entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkEntryMetadata {
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub details: Option<Box<WalkFileMetadata>>,
}

/// Cheap enumeration metadata, never content/MIME detection or target probing.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct WalkFileMetadata {
    pub size: u64,
    pub created_at_ms: Option<i64>,
    pub modified_at_ms: Option<i64>,
    /// Unknown when only the backend's generic metadata probe was available.
    pub readonly: Option<bool>,
    pub is_symlink: bool,
}

impl From<FileMetadata> for WalkEntryMetadata {
    fn from(metadata: FileMetadata) -> Self {
        Self::from_probe(metadata, true)
    }
}

impl WalkEntryMetadata {
    pub(super) fn from_probe(metadata: FileMetadata, include_details: bool) -> Self {
        Self {
            is_directory: metadata.is_directory,
            is_file: metadata.is_file,
            is_symlink: metadata.is_symlink,
            details: include_details.then(|| Box::new(WalkFileMetadata {
                size: metadata.size,
                // Generic executor metadata uses zero for unavailable timestamps.
                created_at_ms: (metadata.created_at_ms != 0).then_some(metadata.created_at_ms),
                modified_at_ms: (metadata.modified_at_ms != 0).then_some(metadata.modified_at_ms),
                readonly: None,
                is_symlink: metadata.is_symlink,
            })),
        }
    }
}
