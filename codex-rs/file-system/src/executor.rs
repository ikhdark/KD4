//! The filesystem operations of the executor and their read streams.

use crate::FileDigest;
use crate::FileMutationOutcome;
use crate::FileMutationRetention;
use crate::FileRangeRead;
use crate::ReadDirectoryOutcome;
use crate::ReadDirectoryPage;
use crate::ReadDirectoryPageOptions;
use crate::walk::entry::WalkDirectoryEntry;
use crate::walk::options::WalkOptions;
use crate::WalkOutcome;
use crate::walk;
use bytes::Bytes;
use codex_utils_path_uri::PathUri;
use futures::Stream;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

/// Maximum chunk size returned by [`ExecutorFileSystem::read_file_stream`].
pub const FILE_READ_CHUNK_SIZE: usize = 1024 * 1024;
/// Maximum payload of one revision-bound seek read (not a whole-file snapshot).
pub const FILE_RANGE_MAX_BYTES: usize = 64 * 1024;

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
}

impl Stream for FileSystemReadStream {
    type Item = FileSystemResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// The filesystem operations that crates below the executor use.
pub trait ExecutorFileSystem: Send + Sync {
    /// Child-name case policy of an existing directory in this filesystem.
    /// `None` means unknown, not insensitive. This observation is not permanent.
    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>>;

    /// Git's effective ignore matching policy for this repository.
    fn gitignore_case_sensitive<'a>(
        &'a self,
        repository: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>>;

    /// Resolves a path within this filesystem.
    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, PathUri>;

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>>;

    /// Reads a file as a stream of chunks no larger than [`FILE_READ_CHUNK_SIZE`].
    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream>;

    /// Read at most FILE_RANGE_MAX_BYTES at an absolute byte offset. The read
    /// checks for changes while it runs and rejects a mismatched expected
    /// revision. Matching metadata revisions do not prove consistency across
    /// pages under concurrent writes. Never emulate this by collecting
    /// the file or by returning an unversioned stream.
    fn read_file_range<'a>(
        &'a self,
        path: &'a PathUri,
        start: u64,
        len: usize,
        expected_revision: Option<&'a str>,
    ) -> ExecutorFileSystemFuture<'a, FileRangeRead>;

    /// Hash every byte of one opened regular file with SHA-256 in a single
    /// operation. `None` means a change or replacement was detected.
    /// A successful digest is over the observed bytes and cannot exclude
    /// concurrent changes that leave the revision unchanged. Never emulate this with per-page
    /// reads or by collecting the file.
    fn checksum_file<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<FileDigest>>;

    /// Performs two bounded reads and returns at most `max_bytes` when they agree.
    ///
    /// Returns `None` if the file exceeds the limit or two bounded reads do not
    /// return identical bytes. Replacements and changes observed during either
    /// read are rejected.
    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>>;

    /// A bounded acquisition with optional opened-object provenance. Absence of
    /// that provenance must not be used to certify a canonical inspection target.
    fn read_file_bounded_with_source<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<std::path::PathBuf>)>>;

    /// Stable snapshot with opened-source identity, rejecting links in every
    /// path component.
    fn read_file_bounded_no_follow<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<std::path::PathBuf>)>>;

    /// Reads a stable bounded snapshot while keeping every open beneath `root`.
    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>>;

    /// Reads a file and decodes it as UTF-8 text.
    fn read_file_text<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, String> {
        Box::pin(async move {
            let bytes = self.read_file(path).await?;
            String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    /// Enforce the expected preimage at the mutation boundary, or refuse. A
    /// separate read, check and write would lose late external edits.
    /// None is expected absence / requested deletion, respectively. The rule for
    /// the replaced or deleted object never recreates it from bytes.
    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: FileMutationRetention,
    ) -> ExecutorFileSystemFuture<'a, FileMutationOutcome>;

    /// Ensure a patch destination's parent tree exists. The lease owns the
    /// directories that were created; there is none when nothing was missing.
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>>;

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        create_directory_options: CreateDirectoryOptions,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata>;

    /// Reads at most `max_entries` raw directory entries without first
    /// materializing the complete directory.
    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome>;

    /// Read one bounded page; never interpret its cursor as an operational path.
    fn read_directory_page<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadDirectoryPageOptions,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage>;

    /// Bounded enumeration that pins the directory and its ancestors without
    /// following redirects. Each entry carries the link-aware kind, and on
    /// request the metadata, that the enumeration already obtained.
    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>>;

    /// Recursively lists descendants without following directory symlinks.
    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome>;

    /// Performs a bounded walk using the primitive filesystem operations.
    ///
    /// Each bounded batch is sorted, but a truncated walk need not contain the
    /// globally first names in a directory.
    fn walk_via_directory_reads<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(walk::walk_via_directory_reads(self, path, options))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        remove_options: RemoveOptions,
    ) -> ExecutorFileSystemFuture<'a, ()>;

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        copy_options: CopyOptions,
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
