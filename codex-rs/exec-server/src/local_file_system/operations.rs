//! Owns the operations of the local filesystem behind `ExecutorFileSystem`.

use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_file_system::WalkDirectoryEntry;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::path::PathBuf;
use tokio::io;
use tokio_util::io::ReaderStream;

use super::LocalFileSystem;
use super::LocalPatchParentsLease;
use super::check_file_system_cancelled;
use super::directory_page;
use super::file_metadata;
use super::metadata_following_links;
use super::mutations;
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
use codex_file_system::ExecutorFileSystemFuture;
use codex_file_system::FILE_READ_CHUNK_SIZE;
use crate::FileMetadata;
use codex_file_system::FileSystemReadStream;
use codex_file_system::FileSystemResult;
use crate::PatchParentsLease;
use codex_file_system::ReadDirectoryOutcome;
use crate::RemoveOptions;
use crate::WalkOptions;
use codex_file_system::WalkOutcome;
use crate::regular_file;

const SOURCE_CHANGED: &str = "opened source changed during acquisition";

impl LocalFileSystem {
    fn bounded_source<'a>(
        path: &'a PathUri,
        max_bytes: usize,
        open: fn(&std::path::Path) -> io::Result<(std::fs::File, std::fs::Metadata)>,
        policy: super::snapshot::ReopenPolicy,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                let mut source = None;
                let mut changed_name = false;
                let bytes = super::snapshot::read_bounded_source_sync(
                    || {
                        let (file, metadata) = open(path.as_path())?;
                        let opened = codex_file_system::resolved_file_path(&file)
                            .map_err(|error| policy.handle_error(error))?;
                        if source.as_ref().is_some_and(|first| first != &opened) {
                            // Ordinary inspection must not fall back to an unbound range read.
                            if matches!(policy, super::snapshot::ReopenPolicy::Snapshot) {
                                return Err(io::Error::other(SOURCE_CHANGED));
                            }
                            changed_name = true;
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                SOURCE_CHANGED,
                            ));
                        }
                        source = Some(opened);
                        Ok((file, metadata))
                    },
                    max_bytes,
                    &cancel,
                    policy,
                );
                if changed_name { return Ok(None); }
                let bytes = bytes?;
                Ok(bytes.map(|bytes| (bytes, source)))
            })
            .await
        })
    }

    async fn open_file_for_read(
        &self,
        path: &PathUri,
    ) -> FileSystemResult<tokio::fs::File> {
        let path = path.to_abs_path()?;
        regular_file::open(path.as_path()).await
    }
}

impl ExecutorFileSystem for LocalFileSystem {
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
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
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        directory_page::read_directory_page(path, options)
    }

    fn read_file_range<'a>(
        &'a self,
        path: &'a PathUri,
        start: u64,
        len: usize,
        expected_revision: Option<&'a str>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileRangeRead> {
        Box::pin(async move {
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
    ) -> ExecutorFileSystemFuture<'a, Option<codex_file_system::FileDigest>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                checksum_file_sync(path.as_path(), &cancel)
            })
            .await
        })
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(async move {
            // A walk pins its root chain once and holds it until the
            // walk ends; each directory read then re-checks that chain through
            // the held handles and pins only its own components below the root.
            // If the root cannot be pinned, every read keeps the full per-read
            // chain, so the first enumeration reports the same refusal as before.
            let _pinned_root = pin_walk_root(path).await;
            self.walk_via_directory_reads(path, options).await
        })
    }

    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: codex_file_system::FileMutationRetention,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            // Like ordinary writes, this owned worker must finish after caller
            // cancellation so publication/recovery can be reconciled truthfully.
            tokio::task::spawn_blocking(move || {
                // Only a patch that already expects an existing file and binds
                // its opened target follows a final link; creates and rollback
                // never follow a new link.
                let follow = matches!(
                    retention,
                    codex_file_system::FileMutationRetention::PatchPublish { .. }
                ) && expected.is_some();
                let target = if replacement.is_some() && follow {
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

    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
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
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
            codex_git_utils::repository_ignore_case(repository.to_path_buf()).await
                .map(|ignore_case| Some(!ignore_case))
                .map_err(std::io::Error::other)
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            let canonicalized =
                AbsolutePathBuf::from_absolute_path(tokio::fs::canonicalize(path.as_path()).await?)?;
            Ok(PathUri::from_abs_path(&canonicalized))
        })
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            let (file, metadata) = regular_file::open_with_metadata(path.as_path()).await?;
            read_file_payload_capped(file, metadata.len()).await
        })
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                read_bounded_file_sync(
                    || regular_file::open_sync(path.as_path()),
                    max_bytes,
                    &cancel,
                )
            })
            .await
        })
    }

    fn read_file_bounded_with_source<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        Self::bounded_source(path, max_bytes, regular_file::open_sync, super::snapshot::ReopenPolicy::Snapshot)
    }

    fn read_file_bounded_no_follow<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        Self::bounded_source(path, max_bytes, codex_file_system::open_guarded_file_no_follow, super::snapshot::ReopenPolicy::Guarded)
    }

    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            let root = root.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                check_file_system_cancelled(&cancel)?;
                let canonical_root = std::fs::canonicalize(root.as_path())?;
                let _capture = codex_file_system::guard_patch_read(path.as_path())?;
                let canonical_path = std::fs::canonicalize(path.as_path())?;
                if !canonical_path.starts_with(&canonical_root) {
                    return Err(codex_file_system::outside_root_error());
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
        })
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            let file = self.open_file_for_read(path).await?;
            Ok(FileSystemReadStream::new(ReaderStream::with_capacity(
                file,
                FILE_READ_CHUNK_SIZE,
            )))
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(mutations::write_file(path, contents))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(mutations::create_directory(path, options))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(async move {
            let path = path.to_abs_path()?;
            // One blocking task. A path that is not a link is its own target, so
            // only links need a second, target-following query.
            let (metadata, is_symlink) =
                tokio::task::spawn_blocking(move || metadata_following_links(path.as_path()))
            .await
            .map_err(io::Error::other)??;
            Ok(file_metadata(&metadata, is_symlink))
        })
    }

    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        Box::pin(async move {
            if max_entries == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    super::walk::ZERO_ENTRY_LIMIT,
                ));
            }
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                read_directory_sync(path.as_path(), max_entries, &cancel)
            })
            .await
        })
    }

    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        read_directory_for_walk(path, max_entries, include_metadata)
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(mutations::remove(path, options))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(mutations::copy(source_path, destination_path, options))
    }
}
