//! Executor filesystem contracts and native helpers. The current native
//! mutation, confinement, and directory guard implementations require Windows.

mod atomic_write;
mod bound_output;
mod conditional_mutation;
mod confined_file;
mod copy_failure;
mod directory_guard;
mod executor;
mod file_security;
mod find_up;
mod handle_info;
mod patch_capture;
mod persist_synced;
mod text_diagnostics;
mod walk;

pub use bound_output::BoundOutput;
pub use conditional_mutation::FileMutationOutcome;
pub use conditional_mutation::FileMutationRetention;
pub use conditional_mutation::RetainedFile;
pub use conditional_mutation::mutate_file_if_matches;
pub use conditional_mutation::mutate_file_if_matches_observing_displaced_delete_denial;
pub use conditional_mutation::mutate_file_if_matches_with_retention;
pub use confined_file::directory_case_sensitive;
pub use confined_file::open_confined_file;
pub use confined_file::open_guarded_file_no_follow;
pub use confined_file::open_guarded_regular_file_for_read;
pub use confined_file::open_regular_file_for_read;
pub use confined_file::open_regular_file_no_follow;
pub use confined_file::open_confined_file_with_metadata;
pub use confined_file::resolved_file_path;
pub use copy_failure::CopyFailure;
pub use directory_guard::CreatedPatchParents;
pub use directory_guard::create_patch_parent_directories;
pub use directory_guard::lock_directory_chain;
pub use directory_guard::lock_directory_components_below;
pub use directory_guard::open_pinned_directory_for_listing;
pub use directory_guard::validate_pinned_directories;
pub use executor::ExecutorFileSystem;
pub use executor::ExecutorFileSystemFuture;
pub use executor::FILE_RANGE_MAX_BYTES;
pub use executor::FILE_READ_CHUNK_SIZE;
pub use executor::FileSystemDiscoveryIdentity;
pub use executor::FileSystemReadStream;
pub use executor::FileSystemResult;
pub use executor::FileSystemSandboxContext;
pub use executor::PatchParentPreparation;
pub use executor::PatchParentsLease;
pub use executor::RegularFileRead;
pub use executor::read_regular_file_via_metadata;
pub use find_up::FindUpErrorPolicy;
pub use find_up::find_nearest_ancestor_with_markers;
pub use find_up::find_nearest_native_ancestor_with_markers;
pub use handle_info::NativeFileIdentity;
pub use handle_info::file_identity;
pub use handle_info::native_file_identity;
pub use patch_capture::guard_patch_read;
pub use patch_capture::prepare_patch_capture;
pub use patch_capture::prepare_patch_capture_namespace;
pub use patch_capture::try_acquire_patch_capture;
pub use patch_capture::with_guard_memo;
pub use persist_synced::persist_synced_file;
pub use text_diagnostics::DecodingError;
pub use text_diagnostics::DecodingErrorKind;
pub use text_diagnostics::Encoding as TextEncoding;
pub use text_diagnostics::EncodingDetection;
pub use text_diagnostics::FinalNewline;
pub use text_diagnostics::LineEndings;
pub use text_diagnostics::TextDiagnostics;
pub use text_diagnostics::TextDiagnosticsScanner;
pub use walk::filters::WalkFilters;
pub use walk::response::MAX_WALK_RESPONSE_BYTES;
pub use walk::response::WalkEntry;
pub use walk::response::WalkEntryKind;
pub use walk::response::WalkError;
pub use walk::response::WalkOutcome;
pub use walk::response::WalkStop;
pub use walk::response::WalkStopReason;
pub use walk::response::WalkSummary;

use codex_utils_path_uri::PathUri;
use std::io;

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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRangeRead {
    pub bytes: Vec<u8>,
    pub file_bytes: u64,
    /// Weak opened-object identity and metadata revision. Equal tokens do not
    /// establish that the bytes from different reads came from one version.
    pub revision: String,
}

/// SHA-256 of the bytes observed from one opened regular file; no bytes are
/// retained. With concurrent writers, this is not a point-in-time snapshot.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDigest {
    /// Lowercase hexadecimal SHA-256.
    pub sha256: String,
    pub file_bytes: u64,
    /// The same opaque opened-object revision as [`FileRangeRead::revision`].
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_diagnostics: Option<TextDiagnostics>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CreateDirectoryOptions {
    pub recursive: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoveOptions {
    pub recursive: bool,
    pub force: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyOptions {
    pub recursive: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileMetadata {
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    /// Size in bytes.
    pub size: u64,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryEntry {
    pub file_name: String,
    pub is_directory: bool,
    pub is_file: bool,
}

/// Default entry budget for opt-in directory pages.
pub const DEFAULT_READ_DIRECTORY_PAGE_LIMIT: u32 = 256;
pub const MAX_READ_DIRECTORY_PAGE_CURSOR_BYTES: usize = 6 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadDirectoryPageOptions {
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl ReadDirectoryPageOptions {
    pub fn validate(&self) -> FileSystemResult<()> {
        if !(1..=1024).contains(&self.limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory page limit must be between 1 and 1024",
            ));
        }
        if self.cursor.as_ref().is_some_and(|cursor| {
            cursor.is_empty() || cursor.len() > MAX_READ_DIRECTORY_PAGE_CURSOR_BYTES
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid directory page cursor",
            ));
        }
        Ok(())
    }
}

/// Direct children in UTF-8 name order. Pages are live reads, not a snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryPage {
    pub entries: Vec<ReadDirectoryEntry>,
    pub next_cursor: Option<String>,
}

/// A producer-bounded directory read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryOutcome<T = ReadDirectoryEntry> {
    pub entries: Vec<T>,
    /// Number of raw directory entries consumed from the filesystem.
    pub entries_examined: usize,
    /// Whether the read stopped because it exhausted its entry budget.
    ///
    /// This is conservative: it may be true when the directory contains
    /// exactly `entries_examined` entries.
    pub limit_reached: bool,
}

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
    fn sort_name(&self) -> &str {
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
    fn from_probe(metadata: FileMetadata, include_details: bool) -> Self {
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

/// Bounds for a recursive filesystem walk.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkOptions {
    /// Maximum directory depth below the root that may be traversed.
    pub max_depth: usize,
    /// Maximum number of directories that may be traversed, including the root.
    pub max_directories: usize,
    /// Maximum number of directory entries that may be examined. With include
    /// filters it instead bounds the matching files returned; examined entries
    /// then remain bounded by the walk's hard maximum.
    pub max_entries: usize,
    /// Whether directory symlinks should be followed; omitted by older clients.
    #[serde(default)]
    pub follow_directory_symlinks: bool,
    /// Aggregate during traversal instead of retaining individual entry paths.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub summary_only: bool,
    /// Retain cheap entry metadata from enumeration; default false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_metadata: bool,
    /// Whether directories whose names start with `.` should be returned but not traversed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prune_hidden_directories: bool,
    /// Apply ancestor and nested `.gitignore` files inside Git repositories only,
    /// independently of hidden traversal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub apply_gitignore: bool,
    #[serde(default, skip_serializing_if = "WalkFilters::is_empty")]
    pub filters: WalkFilters,
}

pub use atomic_write::AtomicWriteLock;
pub use atomic_write::SymlinkWritePaths;
pub use atomic_write::acquire_atomic_write_lock;
pub use atomic_write::acquire_resolved_atomic_write_lock;
pub use atomic_write::atomic_write_error_was_published;
pub use atomic_write::atomic_write_lock_path;
pub use atomic_write::resolve_symlink_write_paths;
pub use atomic_write::try_acquire_atomic_write_lock;
pub use atomic_write::replace_bytes_preserving_security;
pub use atomic_write::write_atomically;
pub use atomic_write::write_atomically_with;
pub use atomic_write::write_bytes_atomically;
pub use atomic_write::write_bytes_atomically_preserving_permissions;
pub use atomic_write::write_bytes_atomically_with_file_sync;
pub use atomic_write::write_bytes_atomically_without_sync;
pub use atomic_write::write_credential_bytes_durably;
