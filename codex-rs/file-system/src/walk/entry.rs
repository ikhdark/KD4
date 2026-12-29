//! Owns what one directory read reports to a walk about an entry.

use codex_utils_path_uri::PathUri;

/// Walk classification captured by the enumerating backend, when available.
/// This is an observation, not a stable snapshot or an authorization decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalkDirectoryEntry {
    Entry {
        file_name: String,
        metadata: WalkEntryMetadata,
    },
    /// Exceptional locators are boxed so ordinary batches retain their size.
    NativeEntry(Box<NativeWalkDirectoryEntry>),
}

/// A native child whose operational identity cannot be reconstructed from a
/// Unicode basename and its parent URI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeWalkDirectoryEntry {
    pub path: PathUri,
    /// Display-only when `name_is_lossless` is false.
    pub file_name: String,
    pub name_is_lossless: bool,
    pub metadata: WalkEntryMetadata,
}

impl WalkDirectoryEntry {
    pub(super) fn sort_name(&self) -> &str {
        match self {
            Self::Entry { file_name, .. } => file_name,
            Self::NativeEntry(entry) => &entry.file_name,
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
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct WalkFileMetadata {
    pub size: u64,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    pub readonly: bool,
    pub is_symlink: bool,
}
