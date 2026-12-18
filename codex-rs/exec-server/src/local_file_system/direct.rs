use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_file_system::WalkDirectoryEntry;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::path::PathBuf;
use tokio::io;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use super::DirectFileSystem;
use super::LocalPatchParentsLease;
use super::MAX_READ_FILE_BYTES;
use super::check_file_system_cancelled;
use super::directory_entry;
use super::directory_page;
use super::file_metadata;
use super::file_too_large_error;
use super::metadata_following_links;
use super::read_directory_sync;
use super::read_file_payload_capped;
use super::run_cancellable_file_system_task;
use super::snapshot::checksum_file_sync;
use super::snapshot::read_bounded_file_sync;
use super::snapshot::read_file_range_sync;
use super::walk::pin_walk_root;
use super::walk::read_directory_for_walk;
use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::ExecutorFileSystem;
use crate::ExecutorFileSystemFuture;
use crate::FILE_READ_CHUNK_SIZE;
use crate::FileMetadata;
use crate::FileSystemReadStream;
use crate::FileSystemResult;
use crate::FileSystemSandboxContext;
use crate::PatchParentsLease;
use crate::ReadDirectoryEntry;
use crate::ReadDirectoryOutcome;
use crate::RemoveOptions;
use crate::WalkOptions;
use crate::WalkOutcome;
use crate::regular_file;

impl DirectFileSystem {
    async fn open_file_for_read(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<tokio::fs::File> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        regular_file::open(path.as_path()).await
    }

    async fn canonicalize(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<PathUri> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        let canonicalized =
            AbsolutePathBuf::from_absolute_path(tokio::fs::canonicalize(path.as_path()).await?)?;
        Ok(PathUri::from_abs_path(&canonicalized))
    }

    async fn read_file(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        let _ = sandbox;
        self.read_file_capped(path, MAX_READ_FILE_BYTES as usize, None)
            .await
    }

    pub(crate) async fn read_file_capped(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        let _ = sandbox;
        let max_bytes = (max_bytes as u64).min(MAX_READ_FILE_BYTES);
        let path = path.to_abs_path()?;
        let (file, metadata) = regular_file::open_with_metadata(path.as_path()).await?;
        read_file_payload_capped(file, metadata.len(), max_bytes).await
    }

    async fn read_file_bounded(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            read_bounded_file_sync(
                || regular_file::open_sync(path.as_path()),
                max_bytes,
                &cancel,
            )
        })
        .await
    }

    async fn read_file_bounded_confined(
        &self,
        path: &PathUri,
        root: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        let root = root.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            check_file_system_cancelled(&cancel)?;
            let canonical_root = std::fs::canonicalize(root.as_path())?;
            let _capture = codex_file_system::guard_patch_read(path.as_path())?;
            let canonical_path = std::fs::canonicalize(path.as_path())?;
            if !canonical_path.starts_with(&canonical_root) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file resolves outside the confined root",
                ));
            }
            read_bounded_file_sync(
                || {
                    codex_file_system::open_confined_file_with_metadata(
                        &canonical_root,
                        &canonical_path,
                    )
                },
                max_bytes,
                &cancel,
            )
        })
        .await
    }

    async fn read_file_stream(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileSystemReadStream> {
        let file = self.open_file_for_read(path, sandbox).await?;
        Ok(FileSystemReadStream::new(ReaderStream::with_capacity(
            file,
            FILE_READ_CHUNK_SIZE,
        )))
    }

    async fn get_metadata(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        // One blocking task. A path that is not a link is its own target, so
        // only links need a second, target-following query.
        let (metadata, is_symlink) =
            tokio::task::spawn_blocking(move || metadata_following_links(path.as_path()))
        .await
        .map_err(io::Error::other)??;
        Ok(file_metadata(&metadata, is_symlink))
    }

    async fn read_directory(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<ReadDirectoryEntry>> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            read_directory_sync(path.as_path(), None, &cancel, true, directory_entry)
        })
        .await
        .map(|outcome| outcome.entries)
    }

    async fn read_directory_bounded(
        &self,
        path: &PathUri,
        max_entries: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<ReadDirectoryOutcome> {
        let _ = sandbox;
        if max_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bounded directory read limit must be greater than zero",
            ));
        }
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            read_directory_sync(
                path.as_path(),
                Some(max_entries),
                &cancel,
                true,
                directory_entry,
            )
        })
        .await
    }
}

impl ExecutorFileSystem for DirectFileSystem {
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            let runtime = tokio::runtime::Handle::current();
            run_cancellable_file_system_task(move |cancel| {
                check_file_system_cancelled(&cancel)?;
                let created = codex_file_system::create_patch_parent_directories(path.as_path())?;
                Ok((!created.is_empty()).then(|| Box::new(LocalPatchParentsLease {
                    created: Some(created),
                    runtime,
                }) as Box<dyn PatchParentsLease>))
            }).await
        })
    }

    fn read_directory_page<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadDirectoryPageOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        let _ = sandbox;
        directory_page::read_directory_page(path, options)
    }

    fn read_file_range<'a>(
        &'a self,
        path: &'a PathUri,
        start: u64,
        len: usize,
        expected_revision: Option<&'a str>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileRangeRead> {
        Box::pin(async move {
            let _ = sandbox;
            if !(1..=codex_file_system::FILE_RANGE_MAX_BYTES).contains(&len)
                || start.checked_add(len as u64).is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid byte range length or offset",
                ));
            }
            let path = path.to_abs_path()?;
            let expected = expected_revision.map(str::to_owned);
            run_cancellable_file_system_task(move |cancel| {
                read_file_range_sync(path.as_path(), start, len, expected.as_deref(), &cancel)
            })
            .await
        })
    }

    fn checksum_file<'a>(
        &'a self,
        path: &'a PathUri,
        include_text_diagnostics: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<codex_file_system::FileDigest>> {
        Box::pin(async move {
            let _ = sandbox;
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                checksum_file_sync(path.as_path(), include_text_diagnostics, &cancel)
            })
            .await
        })
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(async move {
            // A no-follow walk pins its root chain once and holds it until the
            // walk ends; each directory read then re-checks that chain through
            // the held handles and pins only its own components below the root.
            // If the root cannot be pinned, every read keeps the full per-read
            // chain, so the first enumeration reports the same refusal as before.
            let _pinned_root = if options.follow_directory_symlinks {
                None
            } else {
                pin_walk_root(path).await
            };
            self.walk_via_directory_reads(path, options, sandbox).await
        })
    }

    /// Every request in one blocking task, in order, with the trait default's
    /// per-request semantics (guarded metadata probes, stored-name lookup and
    /// canonicalization); parent canonicalization is shared across candidates.
    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [codex_file_system::FileSystemLookup],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<codex_file_system::FileSystemLookupResult>> {
        let _ = sandbox;
        Box::pin(lookup_batch_direct(requests.to_vec()))
    }

    /// The trait default's ordered probe sequence in one blocking task instead
    /// of one guarded task per PATH x PATHEXT candidate.
    fn first_regular_file<'a>(
        &'a self,
        candidates: &'a [PathUri],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        let _ = sandbox;
        let candidates = candidates.to_vec();
        Box::pin(run_cancellable_file_system_task(move |cancel| {
            codex_file_system::with_guard_memo(|| first_regular_file_sync(&candidates, &cancel))
        }))
    }

    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        self.mutate_file_if_matches_with_retention(path, expected, replacement, codex_file_system::FileMutationRetention::None, sandbox)
    }

    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: codex_file_system::FileMutationRetention,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(async move {
            let _ = sandbox;
            let path = path.to_abs_path()?;
            // Like ordinary writes, this owned worker must finish after caller
            // cancellation so publication/recovery can be reconciled truthfully.
            tokio::task::spawn_blocking(move || {
                // Preserve existing final-file-symlink write semantics. The
                // patch delta remains inexact for that nonordinary endpoint.
                let target = if replacement.is_some() && matches!(&retention,
                    codex_file_system::FileMutationRetention::None
                    | codex_file_system::FileMutationRetention::RetainReplaced
                    | codex_file_system::FileMutationRetention::RestoreDeleted(_)) {
                    codex_file_system::resolve_symlink_write_paths(path.as_path())?.write_path
                } else {
                    path.as_path().to_path_buf()
                };
                codex_file_system::mutate_file_if_matches_with_retention(
                    &target,
                    expected.as_deref(),
                    replacement.as_deref(),
                    retention,
                )
            })
            .await
            .map_err(io::Error::other)?
        })
    }

    fn uses_host_native_paths(&self) -> bool {
        true
    }

    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
            let _ = sandbox;
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                check_file_system_cancelled(&cancel)?;
                codex_file_system::directory_case_sensitive(path.as_path())
            })
            .await
        })
    }

    fn gitignore_case_sensitive<'a>(
        &'a self,
        repository: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
            if sandbox.is_some() {
                return Ok(None);
            }
            codex_git_utils::repository_ignore_case(repository.to_path_buf()).await
                .map(|ignore_case| Some(!ignore_case))
                .map_err(std::io::Error::other)
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(DirectFileSystem::canonicalize(self, path, sandbox))
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(DirectFileSystem::read_file(self, path, sandbox))
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(DirectFileSystem::read_file_bounded(
            self, path, max_bytes, sandbox,
        ))
    }

    fn read_file_bounded_with_source<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        Box::pin(async move {
            let _ = sandbox;
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                let mut source = None;
                let bytes = read_bounded_file_sync(
                    || {
                        let (file, metadata) = regular_file::open_sync(path.as_path())?;
                        let opened = codex_file_system::resolved_file_path(&file)?;
                        if source.as_ref().is_some_and(|first| first != &opened) {
                            return Err(io::Error::other(
                                "opened source changed during acquisition",
                            ));
                        }
                        source = Some(opened);
                        Ok((file, metadata))
                    },
                    max_bytes,
                    &cancel,
                )?;
                Ok(bytes.map(|bytes| (bytes, source)))
            })
            .await
        })
    }

    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(DirectFileSystem::read_file_bounded_confined(
            self, path, root, max_bytes, sandbox,
        ))
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(DirectFileSystem::read_file_stream(self, path, sandbox))
    }

    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            let file = self.open_file_for_read(path, sandbox).await?;
            if file.metadata().await?.len() > MAX_READ_FILE_BYTES {
                return Err(file_too_large_error(MAX_READ_FILE_BYTES));
            }
            Ok(
                FileSystemReadStream::new(ReaderStream::with_capacity(file, FILE_READ_CHUNK_SIZE))
                    .with_limit(MAX_READ_FILE_BYTES),
            )
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(DirectFileSystem::write_file(self, path, contents, sandbox))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(DirectFileSystem::create_directory(
            self, path, options, sandbox,
        ))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(DirectFileSystem::get_metadata(self, path, sandbox))
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        Box::pin(DirectFileSystem::read_directory(self, path, sandbox))
    }

    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        Box::pin(DirectFileSystem::read_directory_bounded(
            self,
            path,
            max_entries,
            sandbox,
        ))
    }

    fn read_directory_bounded_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        read_directory_for_walk(path, max_entries, include_metadata, sandbox, false)
    }

    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        read_directory_for_walk(path, max_entries, include_metadata, sandbox, true)
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(DirectFileSystem::remove(self, path, options, sandbox))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(DirectFileSystem::copy(
            self,
            source_path,
            destination_path,
            options,
            sandbox,
        ))
    }
}

async fn lookup_batch_direct(
    requests: Vec<codex_file_system::FileSystemLookup>,
) -> FileSystemResult<Vec<codex_file_system::FileSystemLookupResult>> {
    use codex_file_system::FileSystemLookup;
    use codex_file_system::FileSystemLookupResult;
    codex_file_system::validate_lookup_batch(&requests)?;
    run_cancellable_file_system_task(move |cancel| {
        codex_file_system::with_guard_memo(|| {
            let mut results = Vec::with_capacity(requests.len());
            for request in &requests {
                check_file_system_cancelled(&cancel)?;
                let result = match request {
                    FileSystemLookup::Canonicalize { path } => canonicalize_sync(path).map(Some),
                    FileSystemLookup::FirstRegularFile { candidates } => {
                        first_regular_file_sync(candidates, &cancel)
                    }
                };
                results.push(FileSystemLookupResult::from_result(result));
            }
            Ok(results)
        })
    })
    .await
}

/// [`DirectFileSystem::canonicalize`] without its blocking-pool hop.
fn canonicalize_sync(path: &PathUri) -> io::Result<PathUri> {
    let path = path.to_abs_path()?;
    let canonical = AbsolutePathBuf::from_absolute_path(std::fs::canonicalize(path.as_path())?)?;
    Ok(PathUri::from_abs_path(&canonical))
}

/// The first candidate that is a regular file, following links, in order;
/// missing candidates are skipped and any other probe error stops the search.
/// Same probes as [`DirectFileSystem::get_metadata`] per candidate, then the
/// stored file-name case for a non-link match.
fn first_regular_file_sync(candidates: &[PathUri], cancel: &CancellationToken) -> io::Result<Option<PathUri>> {
    for candidate in candidates {
        check_file_system_cancelled(cancel)?;
        let probed = (|| -> io::Result<FileMetadata> {
            let path = candidate.to_abs_path()?;
            let _capture = codex_file_system::guard_patch_read(path.as_path())?;
            let symlink_metadata = std::fs::symlink_metadata(path.as_path())?;
            if symlink_metadata.file_type().is_symlink() {
                let metadata = match std::fs::metadata(path.as_path()) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => symlink_metadata,
                    Err(error) => return Err(error),
                };
                Ok(file_metadata(&metadata, true))
            } else {
                Ok(file_metadata(&symlink_metadata, false))
            }
        })();
        let metadata = match probed {
            Ok(metadata) => metadata,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                continue;
            }
            Err(error) => {
                // Wrapping the diagnostic drops raw_os_error; retain Windows
                // sharing-denial semantics in the portable kind.
                let kind = if matches!(error.raw_os_error(), Some(32 | 33)) {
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
            canonicalize_sync(candidate)
                .ok()
                .and_then(|canonical| canonical.basename())
                .zip(candidate.basename())
                .filter(|(stored, requested)| stored != requested && stored.eq_ignore_ascii_case(requested))
                .and_then(|(stored, _)| candidate.parent()?.join(&stored).ok())
        };
        return Ok(Some(stored.unwrap_or_else(|| candidate.clone())));
    }
    Ok(None)
}
