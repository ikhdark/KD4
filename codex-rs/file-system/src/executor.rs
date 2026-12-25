//! Executor filesystem authority, operation defaults and read streams.

use crate::FileDigest;
use crate::FileMutationOutcome;
use crate::FileMutationRetention;
use crate::FileRangeRead;
use crate::FileSystemLookup;
use crate::FileSystemLookupResult;
use crate::ReadDirectoryEntry;
use crate::ReadDirectoryOutcome;
use crate::ReadDirectoryPage;
use crate::ReadDirectoryPageOptions;
use crate::walk::entry::WalkDirectoryEntry;
use crate::walk::options::WalkOptions;
use crate::WalkOutcome;
use crate::walk;
use bytes::Bytes;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::PathUri;
use futures::Stream;
use futures::StreamExt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

/// Maximum chunk size returned by [`ExecutorFileSystem::read_file_stream`].
pub const FILE_READ_CHUNK_SIZE: usize = 1024 * 1024;
/// Maximum payload of one revision-bound seek read (not a whole-file snapshot).
pub const FILE_RANGE_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSystemSandboxContext {
    pub permissions: PermissionProfile<PathUri>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathUri>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_roots: Vec<PathUri>,
}

/// KD4 runs commands with full access, so the context always carries disabled
/// permissions.
impl Default for FileSystemSandboxContext {
    fn default() -> Self {
        Self {
            permissions: PermissionProfile::Disabled,
            cwd: None,
            workspace_roots: Vec::new(),
        }
    }
}

pub type FileSystemResult<T> = io::Result<T>;

/// Future returned by [`ExecutorFileSystem`] operations.
pub type ExecutorFileSystemFuture<'a, T> =
    Pin<Box<dyn Future<Output = FileSystemResult<T>> + Send + 'a>>;

/// The default of an operation that the backend must bring itself. It refuses, because an
/// emulation would lose the guarantee of the operation.
fn unsupported<'a, T: 'a>(refusal: &'static str) -> ExecutorFileSystemFuture<'a, T> {
    Box::pin(async move { Err(io::Error::new(io::ErrorKind::Unsupported, refusal)) })
}

/// Executor-owned custody of directories that did not exist before a patch.
/// Settlement on success keeps them; rollback may remove only the created
/// directory identities that are still empty.
pub trait PatchParentsLease: Send + Sync {
    fn settle(self: Box<Self>, rollback: bool) -> ExecutorFileSystemFuture<'static, ()>;
}

/// Contents, or a read failure, from a path that was selected as a regular file.
/// Missing paths and other metadata errors are reported by the outer result.
pub enum RegularFileRead {
    NotRegular,
    Selected(FileSystemResult<Vec<u8>>),
}

/// Stream of immutable chunks read from an [`ExecutorFileSystem`].
pub struct FileSystemReadStream {
    inner: Pin<Box<dyn Stream<Item = FileSystemResult<Bytes>> + Send + 'static>>,
}

impl FileSystemReadStream {
    /// Wraps a filesystem byte stream.
    pub fn new(stream: impl Stream<Item = FileSystemResult<Bytes>> + Send + 'static) -> Self {
        Self {
            inner: Box::pin(stream),
        }
    }

    /// Preserve a collecting read's limit while allowing a metadata consumer
    /// to discard body chunks. No successful prefix certifies an oversized file.
    pub fn with_limit(self, max_bytes: u64) -> Self {
        let mut upstream = Some(self);
        let mut used = 0_u64;
        Self::new(futures::stream::poll_fn(move |cx| {
            let Some(stream) = upstream.as_mut() else {
                return Poll::Ready(None);
            };
            let chunk = std::task::ready!(Pin::new(stream).poll_next(cx));
            let result = chunk.map(|chunk| {
                let bytes = chunk?;
                if bytes.len() as u64 > max_bytes - used {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("file exceeds the {max_bytes}-byte read limit"),
                    ));
                }
                used += bytes.len() as u64;
                Ok(bytes)
            });
            if !matches!(&result, Some(Ok(_))) {
                upstream = None;
            }
            Poll::Ready(result)
        }))
    }
}

impl Stream for FileSystemReadStream {
    type Item = FileSystemResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Process-local identity of a filesystem authority. Keep a clone with any
/// reusable discovery result, rather than retaining a bare address that could be reused.
#[derive(Clone, Debug, Default)]
pub struct FileSystemDiscoveryIdentity(std::sync::Arc<()>);

impl PartialEq for FileSystemDiscoveryIdentity {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FileSystemDiscoveryIdentity {}

/// Abstract filesystem access used by components that may operate locally or via
/// a remote environment.
pub trait ExecutorFileSystem: Send + Sync {
    /// An owning identity shared only while this filesystem's discovery authority
    /// is unchanged. Backends without that guarantee must not reuse discovery.
    fn discovery_identity(&self) -> Option<FileSystemDiscoveryIdentity> {
        None
    }

    /// Ordered independent results, including duplicates.
    fn lookup_batch<'a>(
        &'a self,
        _requests: &'a [FileSystemLookup],
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<FileSystemLookupResult>> {
        unsupported("batched path lookups are not supported by this filesystem")
    }

    /// Whether native paths name this Codex process's host filesystem. Foreign
    /// Windows paths are not host paths merely because their syntax matches.
    fn uses_host_native_paths(&self) -> bool {
        false
    }

    /// Child-name case policy of an existing directory in this filesystem.
    /// `None` means unknown, not insensitive. This observation is not permanent.
    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
            let _ = (path, sandbox);
            Ok(None)
        })
    }

    /// Git's effective ignore matching policy for this repository, observed
    /// by the selected executor. Backends unable to query Git under the
    /// requested sandbox must return unknown rather than inspect the host.
    fn gitignore_case_sensitive<'a>(
        &'a self,
        _repository: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async { Ok(None) })
    }

    /// Resolves a path within this filesystem.
    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri>;

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>>;

    /// Inspects a path before reading it, following file symlinks. Non-regular
    /// entries are never read. Keep probe and selected-file errors separate.
    fn read_regular_file<'a>(
        &'a self,
        _path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, RegularFileRead> {
        unsupported("selected regular-file reads are not supported by this filesystem")
    }

    /// Reads a file as a stream of chunks no larger than [`FILE_READ_CHUNK_SIZE`].
    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream>;

    /// Metadata-only consumer stream with the same accepted size as `read_file`.
    fn read_file_metadata_stream<'a>(
        &'a self,
        _path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        unsupported("metadata-only file streams are not supported by this filesystem")
    }

    /// Read at most FILE_RANGE_MAX_BYTES at an absolute byte offset. The backend
    /// checks for changes during the read and rejects a mismatched expected
    /// revision. Matching metadata revisions do not prove consistency across
    /// pages under concurrent writes. Never emulate this by collecting
    /// the file or by returning an unversioned stream.
    fn read_file_range<'a>(
        &'a self,
        _path: &'a PathUri,
        _start: u64,
        _len: usize,
        _expected_revision: Option<&'a str>,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileRangeRead> {
        unsupported("revision-bound byte ranges are not supported by this filesystem")
    }

    /// Hash every byte of one opened regular file with SHA-256 in a single
    /// backend operation. `None` means a change or replacement was detected.
    /// A successful digest is over the observed bytes and cannot exclude
    /// concurrent changes that leave the revision unchanged. Never emulate this with per-page
    /// reads or by collecting the file.
    fn checksum_file<'a>(
        &'a self,
        _path: &'a PathUri,
        _include_text_diagnostics: bool,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<FileDigest>> {
        unsupported("streaming file checksums are not supported by this filesystem")
    }

    /// The first candidate that is a regular file (following links), in order,
    /// spelled with its stored file-name case when the backend reports it.
    /// Missing candidates are skipped; any other probe error stops the search.
    fn first_regular_file<'a>(
        &'a self,
        _candidates: &'a [PathUri],
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        unsupported("regular-file probes are not supported by this filesystem")
    }

    /// Performs two bounded reads and returns at most `max_bytes` when they agree.
    ///
    /// Returns `None` if the file exceeds the limit or two bounded reads do not
    /// return identical bytes. Replacements and changes observed during either
    /// read are rejected.
    fn read_file_bounded<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        unsupported("bounded file reads are not supported by this filesystem")
    }

    /// A bounded acquisition with optional opened-object provenance. Absence of
    /// that provenance must not be used to certify a canonical inspection target.
    fn read_file_bounded_with_source<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<std::path::PathBuf>)>> {
        unsupported("bounded file reads are not supported by this filesystem")
    }

    /// Stable snapshot with opened-source identity, rejecting links in every
    /// path component. Backends without pinned opens must not fall back.
    fn read_file_bounded_no_follow<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<std::path::PathBuf>)>> {
        unsupported("no-follow reads unsupported")
    }

    /// Reads a stable bounded snapshot while keeping every open beneath `root`.
    ///
    /// Implementations must override this method with handle-relative,
    /// opened-handle, or server-side confinement. The default fails closed.
    fn read_file_bounded_confined<'a>(
        &'a self,
        _path: &'a PathUri,
        _root: &'a PathUri,
        _max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        unsupported("confined bounded reads are not implemented by this filesystem")
    }

    /// Reads a file and decodes it as UTF-8 text.
    fn read_file_text<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, String> {
        Box::pin(async move {
            let bytes = self.read_file(path, sandbox).await?;
            String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        })
    }

    /// Reads at most the first `max_bytes` bytes of a file as UTF-8 text, without
    /// collecting the remainder. A file that fits is decoded exactly as by
    /// [`Self::read_file_text`]. For a longer file, a character split by the
    /// cut is dropped, so the text is the longest valid prefix of those bytes
    /// (at least `max_bytes - 3` bytes); invalid UTF-8 inside the prefix is
    /// still an error, but bytes beyond it are never examined. The stream is
    /// dropped early, so backends read at most one extra chunk
    /// ([`FILE_READ_CHUNK_SIZE`]) and release their handle.
    fn read_file_text_prefix<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, String> {
        Box::pin(async move {
            if max_bytes == 0 {
                return Ok(String::new());
            }
            let mut stream = self.read_file_stream(path, sandbox).await?;
            let mut bytes = Vec::new();
            let mut truncated = false;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                let room = max_bytes - bytes.len();
                if chunk.len() > room {
                    bytes.extend_from_slice(&chunk[..room]);
                    truncated = true;
                    break;
                }
                bytes.extend_from_slice(&chunk);
                if room != 0 && bytes.len() == max_bytes {
                    match String::from_utf8(bytes) {
                        Ok(text) => return Ok(text),
                        Err(error) if error.utf8_error().error_len().is_none() => {
                            bytes = error.into_bytes();
                        }
                        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
                    }
                }
            }
            drop(stream);
            let valid_len = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                // Only a character cut by the limit may be incomplete.
                Err(error) if truncated && error.error_len().is_none() => error.valid_up_to(),
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            };
            bytes.truncate(valid_len);
            String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    /// Enforce the expected preimage at the mutation boundary, or refuse.
    /// No default read/check/write fallback: it would lose late external edits.
    /// None is expected absence / requested deletion, respectively.
    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMutationOutcome> {
        self.mutate_file_if_matches_with_retention(path, expected, replacement, FileMutationRetention::None, sandbox)
    }

    /// Like [`Self::mutate_file_if_matches`], with a rule for the replaced or
    /// deleted object. Never recreate a retained object from bytes.
    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        _path: &'a PathUri,
        _expected: Option<Vec<u8>>,
        _replacement: Option<Vec<u8>>,
        _retention: FileMutationRetention,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMutationOutcome> {
        unsupported("conditional file mutation is not supported by this filesystem")
    }

    /// Ensure a patch destination's parent tree exists. The lease owns the
    /// directories that were created; there is none when nothing was missing.
    fn create_patch_parents<'a>(
        &'a self,
        _path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        unsupported("parent directory custody is not supported by this filesystem")
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        create_directory_options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata>;

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>>;

    /// Reads at most `max_entries` raw directory entries without first
    /// materializing the complete directory.
    ///
    /// The default fails closed because implementing this in terms of
    /// [`Self::read_directory`] would not enforce the producer-side bound.
    fn read_directory_bounded<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_entries: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        unsupported("bounded directory reads are not implemented by this filesystem")
    }

    /// Read one bounded page; never interpret its cursor as an operational path.
    fn read_directory_page<'a>(
        &'a self,
        _path: &'a PathUri,
        _options: ReadDirectoryPageOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        unsupported("directory paging is not implemented by this filesystem")
    }

    /// Like [`Self::read_directory_bounded`], optionally retaining link-aware
    /// metadata already obtained during enumeration.
    fn read_directory_bounded_for_walk<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_entries: usize,
        _include_metadata: bool,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        unsupported("bounded directory reads are not implemented by this filesystem")
    }

    /// Bounded enumeration that pins the directory and its ancestors without
    /// following redirects. Unsupported backends must refuse, never lstat/read_dir.
    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        _path: &'a PathUri,
        _max_entries: usize,
        _include_metadata: bool,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        unsupported("no-follow directory enumeration is not supported by this filesystem")
    }

    /// Recursively lists descendants, optionally following directory symlinks.
    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        self.walk_via_directory_reads(path, options, sandbox)
    }

    /// Performs a bounded walk using the primitive filesystem operations.
    ///
    /// Requires producer-bounded directory reads; unsupported backends fail explicitly.
    /// Each bounded batch is sorted, but a truncated walk need not contain the
    /// globally first names in a directory.
    fn walk_via_directory_reads<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(walk::walk_via_directory_reads(self, path, options, sandbox))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        remove_options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        copy_options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()>;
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
