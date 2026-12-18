//! Executor filesystem authority, operation defaults and read streams.

use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::FileDigest;
use crate::FileMetadata;
use crate::FileMutationOutcome;
use crate::FileMutationRetention;
use crate::FileRangeRead;
use crate::FileSystemLookup;
use crate::FileSystemLookupResult;
use crate::ReadDirectoryEntry;
use crate::ReadDirectoryOutcome;
use crate::ReadDirectoryPage;
use crate::ReadDirectoryPageOptions;
use crate::RemoveOptions;
use crate::WalkDirectoryEntry;
use crate::WalkOptions;
use crate::WalkOutcome;
use crate::validate_lookup_batch;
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

/// Executor-owned custody of directories that did not exist before a patch.
/// Settlement on success keeps them; rollback may remove only the created
/// directory identities that are still empty.
pub trait PatchParentsLease: Send + Sync {
    fn settle(self: Box<Self>, rollback: bool) -> ExecutorFileSystemFuture<'static, ()>;
}

/// A backend with bounded remote custody prepares it before file publication.
/// Only missing parents can acquire leases; the caller owns each returned
/// lease immediately, including when a subsequent preparation fails.
pub trait PatchParentPreparation: Send + Sync {
    fn prepare_missing_parent<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>>;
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

async fn collect_bounded_read(
    mut stream: FileSystemReadStream,
    max_bytes: usize,
) -> FileSystemResult<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

/// Compatibility implementation for filesystems without a combined read operation.
pub async fn read_regular_file_via_metadata<F: ExecutorFileSystem + ?Sized>(
    fs: &F,
    path: &PathUri,
    sandbox: Option<&FileSystemSandboxContext>,
) -> FileSystemResult<RegularFileRead> {
    if !fs.get_metadata(path, sandbox).await?.is_file {
        return Ok(RegularFileRead::NotRegular);
    }
    Ok(RegularFileRead::Selected(fs.read_file(path, sandbox).await))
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

    /// Ordered independent results, including duplicates. Isolation backends
    /// override this to use one helper/RPC, without changing probe ordering.
    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [FileSystemLookup],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<FileSystemLookupResult>> {
        Box::pin(async move {
            validate_lookup_batch(requests)?;
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                let result = match request {
                    FileSystemLookup::Canonicalize { path } => self.canonicalize(path, sandbox).await.map(Some),
                    FileSystemLookup::FirstRegularFile { candidates } => self.first_regular_file(candidates, sandbox).await,
                };
                results.push(FileSystemLookupResult::from_result(result));
            }
            Ok(results)
        })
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
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, RegularFileRead> {
        Box::pin(read_regular_file_via_metadata(self, path, sandbox))
    }

    /// Reads a file as a stream of chunks no larger than [`FILE_READ_CHUNK_SIZE`].
    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream>;

    /// Metadata-only consumer stream with the same accepted size/sandbox policy
    /// as `read_file`. Implementations may stream; the safe default preserves
    /// custom collecting readers rather than bypassing their admission limits.
    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            let bytes = Bytes::from(self.read_file(path, sandbox).await?);
            Ok(FileSystemReadStream::new(futures::stream::once(
                std::future::ready(Ok(bytes)),
            )))
        })
    }

    /// Read at most FILE_RANGE_MAX_BYTES at an absolute byte offset. The backend
    /// checks for changes during the read and rejects a mismatched expected
    /// revision. Matching metadata revisions do not prove consistency across
    /// pages under concurrent writes. Never emulate this by collecting
    /// the file or by returning an unversioned stream.
    fn read_file_range<'a>(
        &'a self,
        path: &'a PathUri,
        start: u64,
        len: usize,
        expected_revision: Option<&'a str>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileRangeRead> {
        Box::pin(async move {
            let _ = (path, start, len, expected_revision, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "revision-bound byte ranges are not supported by this filesystem",
            ))
        })
    }

    /// Hash every byte of one opened regular file with SHA-256 in a single
    /// backend operation. `None` means a change or replacement was detected.
    /// A successful digest is over the observed bytes and cannot exclude
    /// concurrent changes that leave the revision unchanged. Never emulate this with per-page
    /// reads or by collecting the file.
    fn checksum_file<'a>(
        &'a self,
        path: &'a PathUri,
        include_text_diagnostics: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<FileDigest>> {
        Box::pin(async move {
            let _ = (path, include_text_diagnostics, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "streaming file checksums are not supported by this filesystem",
            ))
        })
    }

    /// The first candidate that is a regular file (following links), in order,
    /// spelled with its stored file-name case when the backend reports it.
    /// Missing candidates are skipped; any other probe error stops the search.
    /// Backends with per-operation isolation costs must override this to probe
    /// the whole list under one policy decision.
    fn first_regular_file<'a>(
        &'a self,
        candidates: &'a [PathUri],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        Box::pin(async move {
            for candidate in candidates {
                let metadata = match self.get_metadata(candidate, sandbox).await {
                    Ok(metadata) => metadata,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        // Wrapping the diagnostic drops raw_os_error; retain
                        // Windows sharing-denial semantics in the portable kind.
                        let kind = if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
                            io::ErrorKind::PermissionDenied
                        } else {
                            error.kind()
                        };
                        return Err(io::Error::new(
                            kind,
                            format!(
                                "unable to inspect candidate {}: {error}",
                                candidate.inferred_native_path_string()
                            ),
                        ));
                    }
                };
                if !metadata.is_file {
                    continue;
                }
                // Report git.exe rather than a PATHEXT spelling such as git.EXE.
                // A link keeps its own name; canonicalization names its target.
                let stored = if metadata.is_symlink {
                    None
                } else {
                    self.canonicalize(candidate, sandbox)
                        .await
                        .ok()
                        .and_then(|canonical| canonical.basename())
                        .zip(candidate.basename())
                        .filter(|(stored, requested)| {
                            stored != requested && stored.eq_ignore_ascii_case(requested)
                        })
                        .and_then(|(stored, _)| candidate.parent()?.join(&stored).ok())
                };
                return Ok(Some(stored.unwrap_or_else(|| candidate.clone())));
            }
            Ok(None)
        })
    }

    /// Performs two bounded reads and returns at most `max_bytes` when they agree.
    ///
    /// The default checks byte agreement, not atomicity or stable object identity.
    /// Returns `None` if the file exceeds the limit or two bounded reads do not
    /// return identical bytes. Implementations that can also inspect native file
    /// metadata or identity should override this method to reject replacements
    /// and changes observed during either read.
    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        self.read_file_bounded_via_streams(path, max_bytes, sandbox)
    }

    /// A bounded acquisition with optional opened-object provenance. Absence of
    /// that provenance must not be used to certify a canonical inspection target.
    fn read_file_bounded_with_source<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<std::path::PathBuf>)>> {
        Box::pin(async move {
            Ok(self
                .read_file_bounded(path, max_bytes, sandbox)
                .await?
                .map(|bytes| (bytes, None)))
        })
    }

    /// Performs the default bounded read using two [`Self::read_file_stream`] passes.
    ///
    /// Overrides can use this when a backend lacks a native bounded read.
    fn read_file_bounded_via_streams<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let Some(first) =
                collect_bounded_read(self.read_file_stream(path, sandbox).await?, max_bytes)
                    .await?
            else {
                return Ok(None);
            };
            let mut stream = self.read_file_stream(path, sandbox).await?;
            let mut offset = 0usize;
            let mut matches = true;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if chunk.len() > max_bytes.saturating_sub(offset) {
                    return Ok(None);
                }
                let end = offset + chunk.len();
                matches &= first.get(offset..end) == Some(chunk.as_ref());
                offset = end;
                // Continue after a mismatch so later I/O errors are still surfaced.
            }
            Ok((matches && offset == first.len()).then_some(first))
        })
    }

    /// Reads a stable bounded snapshot while keeping every open beneath `root`.
    ///
    /// Implementations must override this method with handle-relative,
    /// opened-handle, or server-side confinement. The default fails closed.
    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let _ = (path, root, max_bytes, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "confined bounded reads are not implemented by this filesystem",
            ))
        })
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
        Box::pin(async move {
            let _ = (path, expected, replacement, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "conditional file mutation is not supported by this filesystem",
            ))
        })
    }

    /// Retained-object settlement must run in the same executor and sandbox as
    /// deletion. Unsupported peers fail closed, never recreate from bytes.
    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: FileMutationRetention,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMutationOutcome> {
        Box::pin(async move {
            if retention == FileMutationRetention::None {
                self.mutate_file_if_matches(path, expected, replacement, sandbox).await
            } else {
                Err(io::Error::new(io::ErrorKind::Unsupported, "retained file mutation is not supported by this filesystem"))
            }
        })
    }

    /// Open a connection-bound preparation when the backend needs all
    /// parent custody admitted before file writes. Other backends keep
    /// on-demand creation; this operation must not create directories.
    fn begin_patch_parent_preparation<'a>(
        &'a self,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentPreparation>>> {
        Box::pin(async { Ok(None) })
    }

    /// Ensure a patch destination's parent tree exists. Backends without
    /// native directory custody retain their original create behavior and
    /// return no rollback lease rather than guessing ownership.
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        Box::pin(async move {
            self.create_directory(path, CreateDirectoryOptions { recursive: true }, sandbox)
                .await?;
            Ok(None)
        })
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
        path: &'a PathUri,
        max_entries: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        Box::pin(async move {
            let _ = (path, max_entries, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bounded directory reads are not implemented by this filesystem",
            ))
        })
    }

    /// Read one bounded page; never interpret its cursor as an operational path.
    fn read_directory_page<'a>(
        &'a self,
        _path: &'a PathUri,
        _options: ReadDirectoryPageOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "directory paging is not implemented by this filesystem",
            ))
        })
    }

    /// Like [`Self::read_directory_bounded`], optionally retaining link-aware
    /// metadata already obtained during enumeration. Backends without that
    /// information retain the walker's bounded metadata-probe fallback.
    fn read_directory_bounded_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        _include_metadata: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        Box::pin(async move {
            let batch = self
                .read_directory_bounded(path, max_entries, sandbox)
                .await?;
            Ok(ReadDirectoryOutcome {
                entries: batch
                    .entries
                    .into_iter()
                    .map(|entry| WalkDirectoryEntry::Entry {
                        file_name: entry.file_name,
                        metadata: None,
                    })
                    .collect(),
                entries_examined: batch.entries_examined,
                limit_reached: batch.limit_reached,
            })
        })
    }

    /// Bounded enumeration that pins the directory and its ancestors without
    /// following redirects. Unsupported backends must refuse, never lstat/read_dir.
    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        Box::pin(async move {
            let _ = (path, max_entries, include_metadata, sandbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no-follow directory enumeration is not supported by this filesystem",
            ))
        })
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
