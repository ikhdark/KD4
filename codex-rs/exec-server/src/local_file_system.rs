use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use codex_file_system::FileSystemDiscoveryIdentity;
use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_file_system::RegularFileRead;
use codex_file_system::WalkDirectoryEntry;
use codex_file_system::WalkEntryMetadata;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::io;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::ExecServerRuntimePaths;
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

const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn file_too_large_error(max_bytes: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("file is too large to read: {max_bytes}-byte read response limit"),
    )
}

pub static LOCAL_FS: LazyLock<Arc<dyn ExecutorFileSystem>> =
    LazyLock::new(|| -> Arc<dyn ExecutorFileSystem> { Arc::new(LocalFileSystem::unsandboxed()) });

#[derive(Clone, Default)]
pub(crate) struct DirectFileSystem {
    // The legacy RPC receipt uses a Unicode path, unlike in-process receipts.
    require_wire_recovery_path: bool,
}

#[derive(Clone, Default)]
pub(crate) struct UnsandboxedFileSystem {
    file_system: DirectFileSystem,
}

#[derive(Clone, Default)]
pub struct LocalFileSystem {
    unsandboxed: UnsandboxedFileSystem,
    discovery_identity: FileSystemDiscoveryIdentity,
}

impl LocalFileSystem {
    pub fn unsandboxed() -> Self {
        Self::default()
    }

    pub fn with_runtime_paths(_runtime_paths: ExecServerRuntimePaths) -> Self {
        Self::unsandboxed()
    }

    pub(crate) fn for_rpc(runtime_paths: ExecServerRuntimePaths) -> Self {
        let mut fs = Self::with_runtime_paths(runtime_paths);
        fs.unsandboxed.file_system.require_wire_recovery_path = true;
        fs
    }

    fn file_system_for<'a>(
        &'a self,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> io::Result<(
        &'a dyn ExecutorFileSystem,
        Option<&'a FileSystemSandboxContext>,
    )> {
        // Legacy policy metadata never selects a helper or restricted backend.
        Ok((&self.unsandboxed, None))
    }
}

impl LocalFileSystem {
    pub(crate) async fn read_file_capped(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        let _ = sandbox;
        self.unsandboxed
            .file_system
            .read_file_capped(path, max_bytes, None)
            .await
    }

    pub(crate) async fn read_regular_file_capped(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<RegularFileRead> {
        // Use the same local authority and cap as read_file_capped.
        let _ = sandbox;
        let path = path.to_abs_path()?;
        let opened = run_cancellable_file_system_task(move |cancel| {
            let (metadata, _) = metadata_following_links(path.as_path())?;
            if !metadata.is_file() {
                return Ok(None);
            }
            check_file_system_cancelled(&cancel)?;
            Ok(Some(regular_file::open_sync(path.as_path())))
        })
        .await?;
        let Some(opened) = opened else {
            return Ok(RegularFileRead::NotRegular);
        };
        let result = match opened {
            Ok((file, metadata)) => {
                read_file_payload_capped(
                    tokio::fs::File::from_std(file),
                    metadata.len(),
                    (max_bytes as u64).min(MAX_READ_FILE_BYTES),
                )
                .await
            }
            Err(error) => Err(error),
        };
        Ok(RegularFileRead::Selected(result))
    }

    pub(crate) async fn open_file_for_read(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<tokio::fs::File> {
        self.unsandboxed.open_file_for_read(path, sandbox).await
    }

    async fn canonicalize(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<PathUri> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.canonicalize(path, sandbox).await
    }

    async fn read_file(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.read_file(path, sandbox).await
    }

    async fn read_file_bounded(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system
            .read_file_bounded(path, max_bytes, sandbox)
            .await
    }

    async fn read_file_bounded_confined(
        &self,
        path: &PathUri,
        root: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system
            .read_file_bounded_confined(path, root, max_bytes, sandbox)
            .await
    }

    async fn read_file_stream(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileSystemReadStream> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.read_file_stream(path, sandbox).await
    }

    async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.write_file(path, contents, sandbox).await
    }

    async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.create_directory(path, options, sandbox).await
    }

    async fn get_metadata(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.get_metadata(path, sandbox).await
    }

    async fn read_directory(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<ReadDirectoryEntry>> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.read_directory(path, sandbox).await
    }

    async fn read_directory_bounded(
        &self,
        path: &PathUri,
        max_entries: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<ReadDirectoryOutcome> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system
            .read_directory_bounded(path, max_entries, sandbox)
            .await
    }

    async fn walk(
        &self,
        path: &PathUri,
        options: WalkOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<WalkOutcome> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.walk(path, options, sandbox).await
    }

    async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system.remove(path, options, sandbox).await
    }

    async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let (file_system, sandbox) = self.file_system_for(sandbox)?;
        file_system
            .copy(source_path, destination_path, options, sandbox)
            .await
    }
}

impl ExecutorFileSystem for LocalFileSystem {
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        Box::pin(async move {
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.create_patch_parents(path, sandbox).await
        })
    }

    fn discovery_identity(&self) -> Option<FileSystemDiscoveryIdentity> {
        Some(self.discovery_identity.clone())
    }

    fn read_regular_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, RegularFileRead> {
        Box::pin(self.read_regular_file_capped(path, MAX_READ_FILE_BYTES as usize, sandbox))
    }

    fn read_directory_page<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadDirectoryPageOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        Box::pin(async move {
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.read_directory_page(path, options, sandbox).await
        })
    }

    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [codex_file_system::FileSystemLookup],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<codex_file_system::FileSystemLookupResult>> {
        Box::pin(async move {
            codex_file_system::validate_lookup_batch(requests)?;
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.lookup_batch(requests, sandbox).await
        })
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
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.read_file_range(path, start, len, expected_revision, sandbox)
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
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.checksum_file(path, include_text_diagnostics, sandbox).await
        })
    }

    fn first_regular_file<'a>(
        &'a self,
        candidates: &'a [PathUri],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        Box::pin(async move {
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.first_regular_file(candidates, sandbox).await
        })
    }

    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(async move {
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.mutate_file_if_matches(path, expected, replacement, sandbox)
                .await
        })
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
            let (fs, sandbox) = self.file_system_for(sandbox)?;
            fs.mutate_file_if_matches_with_retention(path, expected, replacement, retention, sandbox).await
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
            let (file_system, sandbox) = self.file_system_for(sandbox)?;
            file_system.directory_case_sensitive(path, sandbox).await
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(LocalFileSystem::canonicalize(self, path, sandbox))
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(LocalFileSystem::read_file(self, path, sandbox))
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(LocalFileSystem::read_file_bounded(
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
            let (file_system, sandbox) = self.file_system_for(sandbox)?;
            file_system
                .read_file_bounded_with_source(path, max_bytes, sandbox)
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
        Box::pin(LocalFileSystem::read_file_bounded_confined(
            self, path, root, max_bytes, sandbox,
        ))
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(LocalFileSystem::read_file_stream(self, path, sandbox))
    }

    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            let (file_system, sandbox) = self.file_system_for(sandbox)?;
            file_system.read_file_metadata_stream(path, sandbox).await
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(LocalFileSystem::write_file(self, path, contents, sandbox))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(LocalFileSystem::create_directory(
            self, path, options, sandbox,
        ))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(LocalFileSystem::get_metadata(self, path, sandbox))
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        Box::pin(LocalFileSystem::read_directory(self, path, sandbox))
    }

    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        Box::pin(LocalFileSystem::read_directory_bounded(
            self,
            path,
            max_entries,
            sandbox,
        ))
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(LocalFileSystem::walk(self, path, options, sandbox))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(LocalFileSystem::remove(self, path, options, sandbox))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(LocalFileSystem::copy(
            self,
            source_path,
            destination_path,
            options,
            sandbox,
        ))
    }
}

impl UnsandboxedFileSystem {
    async fn open_file_for_read(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<tokio::fs::File> {
        let _ = sandbox;
        self.file_system
            .open_file_for_read(path, /*sandbox*/ None)
            .await
    }

    async fn canonicalize(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<PathUri> {
        let _ = sandbox;
        self.file_system.canonicalize(path, /*sandbox*/ None).await
    }

    async fn read_file(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        let _ = sandbox;
        self.file_system.read_file(path, /*sandbox*/ None).await
    }

    async fn read_file_bounded(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        let _ = sandbox;
        self.file_system
            .read_file_bounded(path, max_bytes, /*sandbox*/ None)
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
        self.file_system
            .read_file_bounded_confined(path, root, max_bytes, /*sandbox*/ None)
            .await
    }

    async fn read_file_stream(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileSystemReadStream> {
        let _ = sandbox;
        self.file_system
            .read_file_stream(path, /*sandbox*/ None)
            .await
    }

    async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        self.file_system
            .write_file(path, contents, /*sandbox*/ None)
            .await
    }

    async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        self.file_system
            .create_directory(path, options, /*sandbox*/ None)
            .await
    }

    async fn get_metadata(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        let _ = sandbox;
        self.file_system.get_metadata(path, /*sandbox*/ None).await
    }

    async fn read_directory(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<ReadDirectoryEntry>> {
        let _ = sandbox;
        self.file_system
            .read_directory(path, /*sandbox*/ None)
            .await
    }

    async fn read_directory_bounded(
        &self,
        path: &PathUri,
        max_entries: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<ReadDirectoryOutcome> {
        let _ = sandbox;
        self.file_system
            .read_directory_bounded(path, max_entries, /*sandbox*/ None)
            .await
    }

    async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        self.file_system
            .remove(path, options, /*sandbox*/ None)
            .await
    }

    async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        self.file_system
            .copy(
                source_path,
                destination_path,
                options,
                /*sandbox*/ None,
            )
            .await
    }
}

impl ExecutorFileSystem for UnsandboxedFileSystem {
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        self.file_system.create_patch_parents(path, None)
    }

    fn read_directory_page<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadDirectoryPageOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        let _ = sandbox;
        self.file_system.read_directory_page(path, options, None)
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
            self.file_system
                .read_file_range(path, start, len, expected_revision, None)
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
            self.file_system.checksum_file(path, include_text_diagnostics, None).await
        })
    }

    // Reach the direct backend's batched probe owners; the trait defaults on
    // this wrapper would issue one guarded blocking task per candidate.
    fn first_regular_file<'a>(
        &'a self,
        candidates: &'a [PathUri],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        Box::pin(async move {
            let _ = sandbox;
            self.file_system.first_regular_file(candidates, None).await
        })
    }

    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [codex_file_system::FileSystemLookup],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<codex_file_system::FileSystemLookupResult>> {
        Box::pin(async move {
            let _ = sandbox;
            self.file_system.lookup_batch(requests, None).await
        })
    }

    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(async move {
            let _ = sandbox;
            self.file_system
                .mutate_file_if_matches(path, expected, replacement, None)
                .await
        })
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
            self.file_system.mutate_file_if_matches_with_retention(path, expected, replacement, retention, None).await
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
            self.file_system.directory_case_sensitive(path, None).await
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(UnsandboxedFileSystem::canonicalize(self, path, sandbox))
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(UnsandboxedFileSystem::read_file(self, path, sandbox))
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(UnsandboxedFileSystem::read_file_bounded(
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
            self.file_system
                .read_file_bounded_with_source(path, max_bytes, None)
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
        Box::pin(UnsandboxedFileSystem::read_file_bounded_confined(
            self, path, root, max_bytes, sandbox,
        ))
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(UnsandboxedFileSystem::read_file_stream(self, path, sandbox))
    }

    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            let _ = sandbox;
            self.file_system.read_file_metadata_stream(path, None).await
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(UnsandboxedFileSystem::write_file(
            self, path, contents, sandbox,
        ))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(UnsandboxedFileSystem::create_directory(
            self, path, options, sandbox,
        ))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(UnsandboxedFileSystem::get_metadata(self, path, sandbox))
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        Box::pin(UnsandboxedFileSystem::read_directory(self, path, sandbox))
    }

    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        Box::pin(UnsandboxedFileSystem::read_directory_bounded(
            self,
            path,
            max_entries,
            sandbox,
        ))
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(async move {
            let _ = sandbox;
            self.file_system.walk(path, options, None).await
        })
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(UnsandboxedFileSystem::remove(self, path, options, sandbox))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(UnsandboxedFileSystem::copy(
            self,
            source_path,
            destination_path,
            options,
            sandbox,
        ))
    }
}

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

    async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        tokio::task::spawn_blocking(move || {
            let paths = codex_file_system::resolve_symlink_write_paths(path.as_path())?;
            codex_file_system::write_bytes_atomically_without_sync(&paths.write_path, &contents)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        if options.recursive {
            tokio::fs::create_dir_all(path.as_path()).await?;
        } else {
            tokio::fs::create_dir(path.as_path()).await?;
        }
        Ok(())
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

    async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        // Metadata and deletion share one worker handoff. Check cancellation
        // again before the destructive step, as the old await boundary allowed.
        run_cancellable_file_system_task(move |cancel| {
            remove_sync(path.as_path(), options, || {
                check_file_system_cancelled(&cancel)
            })
        })
        .await
    }

    async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let source_path = source_path.to_abs_path()?.into_path_buf();
        let destination_path = destination_path.to_abs_path()?.into_path_buf();
        run_cancellable_file_system_task(move |cancel| {
            let metadata = std::fs::symlink_metadata(source_path.as_path())?;
            let file_type = metadata.file_type();

            if file_type.is_dir() {
                if !options.recursive {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "fs/copy requires recursive: true when sourcePath is a directory",
                    ));
                }
                let source_root = std::fs::canonicalize(&source_path)?;
                copy_dir_recursive(&source_path, &destination_path, &source_root, &cancel)?;
                return Ok(());
            }

            if file_type.is_symlink() {
                check_file_system_cancelled(&cancel)?;
                copy_symlink(source_path.as_path(), destination_path.as_path())?;
                return Ok(());
            }

            if file_type.is_file() {
                check_file_system_cancelled(&cancel)?;
                std::fs::copy(source_path.as_path(), destination_path.as_path())?;
                return Ok(());
            }

            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fs/copy only supports regular files, directories, and symlinks",
            ))
        })
        .await
    }
}

struct LocalPatchParentsLease {
    created: Option<codex_file_system::CreatedPatchParents>,
    runtime: tokio::runtime::Handle,
}

impl PatchParentsLease for LocalPatchParentsLease {
    fn settle(mut self: Box<Self>, rollback: bool) -> ExecutorFileSystemFuture<'static, ()> {
        if !rollback {
            // A successful transaction keeps every parent immediately, even
            // if the caller is interrupted before polling settlement futures.
            drop(self.created.take());
            return Box::pin(async { Ok(()) });
        }
        // Dropping an unpolled rollback still triggers abandoned-attempt cleanup.
        Box::pin(async move {
            let Some(created) = self.created.take() else {
                return Ok(());
            };
            self.runtime.spawn_blocking(move || created.rollback())
                .await
                .map_err(io::Error::other)?
        })
    }
}

impl Drop for LocalPatchParentsLease {
    fn drop(&mut self) {
        if let Some(created) = self.created.take() {
            // Covers abandoned callers after native creation won but before
            // they received the lease. Never block a transport/async thread.
            drop(self.runtime.spawn_blocking(move || {
                if let Err(error) = created.rollback() {
                    tracing::warn!(%error, "abandoned patch parent rollback incomplete");
                }
            }));
        }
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
        Box::pin(async move {
            options.validate()?;
            let binding = directory_page_cursor_binding(path);
            let after = options
                .cursor
                .as_deref()
                .map(|cursor| decode_directory_page_cursor(cursor, &binding))
                .transpose()?;
            let path = path.to_abs_path()?;
            run_cancellable_file_system_task(move |cancel| {
                read_directory_page_sync(
                    path.as_path(),
                    options.limit as usize,
                    after.as_deref(),
                    &binding,
                    &cancel,
                )
            })
            .await
        })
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
            let require_wire_recovery_path = self.require_wire_recovery_path;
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
                // Recovery and committed-retention names are generated in the
                // effective target's parent. Check this after following the
                // final symlink, but before any mutation can take effect.
                if require_wire_recovery_path
                    && target.parent().is_some_and(|parent| parent.to_str().is_none())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "mutation target directory cannot be represented in a recovery receipt",
                    ));
                }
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

/// No persistent handles or retained file bytes: each page reopens under its
/// caller's policy, compares the revision, and reads only the bounded range.
/// Default sharing never blocks other processes' writers or deleters, so a
/// page counts only when two reads agree and the handle revision is unchanged:
/// NTFS write/change times have clock-tick granularity, and a same-tick
/// in-place write leaves size and times unchanged. A later page's reopen
/// refuses a replacement.
fn read_file_range_sync(
    path: &Path,
    start: u64,
    len: usize,
    expected: Option<&str>,
    cancel: &CancellationToken,
) -> io::Result<codex_file_system::FileRangeRead> {
    check_file_system_cancelled(cancel)?;
    let (file, metadata) = regular_file::open_sync(path)?;
    let revision = file_range_revision(&file, &metadata)?;
    if expected.is_some_and(|expected| expected != revision) {
        return Err(io::Error::other(
            "file revision changed between byte-range pages; discard the old continuation and start a new read",
        ));
    }
    if start > metadata.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "byte range starts past end of file",
        ));
    }
    let read_len = (metadata.len() - start).min(len as u64) as usize;
    let mut bytes = vec![0u8; read_len];
    let mut check = vec![0u8; read_len];
    let read = read_full_at(&file, start, &mut bytes)?;
    // A concurrent truncation can end either read early; that is a change.
    let agreed =
        read == read_len && read_full_at(&file, start, &mut check)? == read_len && bytes == check;
    check_file_system_cancelled(cancel)?;
    if !agreed || revision != file_range_revision(&file, &file.metadata()?)? {
        return Err(io::Error::other(
            "file changed during byte-range acquisition",
        ));
    }
    Ok(codex_file_system::FileRangeRead {
        bytes,
        file_bytes: metadata.len(),
        revision,
    })
}

/// Fill `buffer` from `offset`, stopping early only at end of file.
fn read_full_at(file: &std::fs::File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;

    let mut filled = 0;
    while filled < buffer.len() {
        let read = file.seek_read(&mut buffer[filled..], offset + filled as u64)?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// One open, one pass, no retained bytes. Each chunk is hashed only when two
/// reads agree (as for range pages); the handle revision is compared before
/// and after, then the path is reopened so a replacement or deletion during
/// the pass is refused. `None` reports a change.
fn checksum_file_sync(
    path: &Path,
    include_text_diagnostics: bool,
    cancel: &CancellationToken,
) -> io::Result<Option<codex_file_system::FileDigest>> {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    check_file_system_cancelled(cancel)?;
    let (file, metadata) = regular_file::open_sync(path)?;
    let revision = file_range_revision(&file, &metadata)?;
    let mut hasher = sha2::Sha256::new();
    let mut diagnostics = include_text_diagnostics
        .then(codex_file_system::TextDiagnosticsScanner::default);
    let mut consume = |chunk: &[u8]| {
        hasher.update(chunk);
        if let Some(diagnostics) = &mut diagnostics {
            diagnostics.push(chunk);
        }
    };
    // Files spanning more than two read chunks overlap acquisition of later
    // chunks with hashing; smaller files keep the single-thread loop.
    let mut outcome = ChunkedChecksum::Unavailable;
    if metadata.len() > PIPELINED_CHECKSUM_MIN_BYTES {
        outcome = checksum_chunks_pipelined(&file, metadata.len(), cancel, &mut consume)?;
    }
    if matches!(outcome, ChunkedChecksum::Unavailable) {
        outcome = checksum_chunks_sequential(&file, metadata.len(), cancel, &mut consume)?;
    }
    let file_bytes = match outcome {
        ChunkedChecksum::Complete(file_bytes) => file_bytes,
        ChunkedChecksum::Changed | ChunkedChecksum::Unavailable => return Ok(None),
    };
    if file_bytes != metadata.len() || revision != file_range_revision(&file, &file.metadata()?)? {
        return Ok(None);
    }
    match regular_file::open_sync(path) {
        Ok((current, current_metadata)) => {
            if revision != file_range_revision(&current, &current_metadata)? {
                return Ok(None);
            }
        }
        Err(error) if is_changed_file_race_error(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    Ok(Some(codex_file_system::FileDigest {
        sha256,
        file_bytes,
        revision,
        text_diagnostics: diagnostics.map(codex_file_system::TextDiagnosticsScanner::finish),
    }))
}

/// Checksums of larger files pipeline chunk acquisition with hashing (measured
/// on 64 MiB: -27%, kd4-io-filesystem-latency-ab); small files gain nothing.
const PIPELINED_CHECKSUM_MIN_BYTES: u64 = 2 * FILE_READ_CHUNK_SIZE as u64;

enum ChunkedChecksum {
    /// Every chunk agreed on both reads and was consumed; total bytes.
    Complete(u64),
    /// Two reads disagreed or the file grew past its opened length.
    Changed,
    /// The pipelined reader could not start; nothing was consumed.
    Unavailable,
}

/// Each chunk is consumed only when two positional reads agree.
fn checksum_chunks_sequential(
    file: &std::fs::File,
    expected_len: u64,
    cancel: &CancellationToken,
    consume: &mut dyn FnMut(&[u8]),
) -> io::Result<ChunkedChecksum> {
    let mut buffer = vec![0u8; FILE_READ_CHUNK_SIZE];
    let mut check = vec![0u8; FILE_READ_CHUNK_SIZE];
    let mut file_bytes = 0u64;
    loop {
        check_file_system_cancelled(cancel)?;
        let read = read_full_at(file, file_bytes, &mut buffer)?;
        if read == 0 {
            return Ok(ChunkedChecksum::Complete(file_bytes));
        }
        if read_full_at(file, file_bytes, &mut check[..read])? != read
            || buffer[..read] != check[..read]
        {
            return Ok(ChunkedChecksum::Changed);
        }
        file_bytes += read as u64;
        if file_bytes > expected_len {
            return Ok(ChunkedChecksum::Changed);
        }
        consume(&buffer[..read]);
    }
}

/// The sequential contract, with a scoped reader thread acquiring and
/// double-checking the next chunks (at most three buffers) while this thread
/// consumes the current one. Chunks are consumed strictly in file order.
fn checksum_chunks_pipelined(
    file: &std::fs::File,
    expected_len: u64,
    cancel: &CancellationToken,
    consume: &mut dyn FnMut(&[u8]),
) -> io::Result<ChunkedChecksum> {
    use std::sync::mpsc;
    enum Chunk {
        Data(Vec<u8>, usize),
        Changed,
        End,
    }
    std::thread::scope(|scope| {
        let (full_tx, full_rx) = mpsc::sync_channel::<io::Result<Chunk>>(2);
        let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..3 {
            let _ = empty_tx.send(vec![0u8; FILE_READ_CHUNK_SIZE]);
        }
        let reader = std::thread::Builder::new()
            .name("checksum-reader".into())
            .spawn_scoped(scope, move || {
                let mut check = vec![0u8; FILE_READ_CHUNK_SIZE];
                let mut offset = 0u64;
                loop {
                    if let Err(error) = check_file_system_cancelled(cancel) {
                        let _ = full_tx.send(Err(error));
                        return;
                    }
                    let Ok(mut buffer) = empty_rx.recv() else {
                        return;
                    };
                    let chunk = (|| {
                        let read = read_full_at(file, offset, &mut buffer)?;
                        if read == 0 {
                            return Ok(Chunk::End);
                        }
                        if read_full_at(file, offset, &mut check[..read])? != read
                            || buffer[..read] != check[..read]
                        {
                            return Ok(Chunk::Changed);
                        }
                        offset += read as u64;
                        Ok(Chunk::Data(std::mem::take(&mut buffer), read))
                    })();
                    let last = !matches!(chunk, Ok(Chunk::Data(..)));
                    if full_tx.send(chunk).is_err() || last {
                        return;
                    }
                }
            });
        if reader.is_err() {
            return Ok(ChunkedChecksum::Unavailable);
        }
        let mut file_bytes = 0u64;
        let outcome = loop {
            if let Err(error) = check_file_system_cancelled(cancel) {
                break Err(error);
            }
            match full_rx.recv() {
                Ok(Ok(Chunk::Data(buffer, read))) => {
                    file_bytes += read as u64;
                    if file_bytes > expected_len {
                        break Ok(ChunkedChecksum::Changed);
                    }
                    consume(&buffer[..read]);
                    let _ = empty_tx.send(buffer);
                }
                Ok(Ok(Chunk::End)) => break Ok(ChunkedChecksum::Complete(file_bytes)),
                Ok(Ok(Chunk::Changed)) => break Ok(ChunkedChecksum::Changed),
                Ok(Err(error)) => break Err(error),
                Err(_) => break Err(io::Error::other("checksum reader stopped")),
            }
        };
        // Release the reader before the scope joins it.
        drop(empty_tx);
        drop(full_rx);
        outcome
    })
}

fn file_range_revision(file: &std::fs::File, metadata: &std::fs::Metadata) -> io::Result<String> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let identity = native_file_identity(file)?;
    let mut basic = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // SAFETY: the live file handle and correctly sized output remain valid.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileBasicInfo,
            basic.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call initialized the output.
    let basic = unsafe { basic.assume_init() };
    Ok(format!(
        "v2:{:x}:{:032x}:{:x}:{:x}:{:x}:{:x}:{:x}",
        identity.volume_serial_number,
        u128::from_be_bytes(identity.file_id),
        metadata.len(),
        metadata.creation_time(),
        metadata.last_write_time(),
        basic.ChangeTime,
        basic.FileAttributes
    ))
}

struct NativeFileState {
    metadata: std::fs::Metadata,
    identity: NativeFileIdentity,
}

/// Keep the drop guard in the awaiting task: dropping a caller stops queued work
/// before it starts, and running work at its next cooperative checkpoint.
async fn run_cancellable_file_system_task<T: Send + 'static>(
    work: impl FnOnce(CancellationToken) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        check_file_system_cancelled(&cancel)?;
        work(cancel)
    })
    .await
    .map_err(io::Error::other)?
}

fn check_file_system_cancelled(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem operation cancelled",
        ));
    }
    Ok(())
}

fn read_bounded_file_sync(
    mut open: impl FnMut() -> io::Result<(std::fs::File, std::fs::Metadata)>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> io::Result<Option<Vec<u8>>> {
    check_file_system_cancelled(cancel)?;
    let (file, metadata) = open()?;
    let expected_len = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    let capacity = if expected_len <= max_bytes {
        expected_len.min(FILE_READ_CHUNK_SIZE)
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(capacity);
    let Some(first) = read_bounded_file_snapshot(file, metadata, max_bytes, cancel, |chunk| {
        bytes.extend_from_slice(chunk)
    })?
    else {
        return Ok(None);
    };
    // A replacement/disappearance after the first read is a changed snapshot.
    let verification: io::Result<bool> = (|| {
        check_file_system_cancelled(cancel)?;
        let (file, metadata) = open()?;
        let mut offset = 0usize;
        let mut matches = true;
        let Some(second) =
            read_bounded_file_snapshot(file, metadata, max_bytes, cancel, |chunk| {
                let end = offset + chunk.len();
                matches &= bytes.get(offset..end) == Some(chunk);
                offset = end;
                // Do not short-circuit: later I/O errors still take precedence.
            })?
        else {
            return Ok(false);
        };
        check_file_system_cancelled(cancel)?;
        let (file, metadata) = open()?;
        let final_state = NativeFileState {
            identity: native_file_identity(&file)?,
            metadata,
        };
        Ok(matches
            && offset == bytes.len()
            && !native_file_metadata_changed(&first.metadata, &second.metadata)
            && first.identity == second.identity
            && !native_file_metadata_changed(&second.metadata, &final_state.metadata)
            && second.identity == final_state.identity)
    })();
    match verification {
        Ok(true) => Ok(Some(bytes)),
        Ok(false) => Ok(None),
        Err(err) if is_changed_file_race_error(err.kind()) => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_bounded_file_snapshot(
    mut file: std::fs::File,
    metadata_before: std::fs::Metadata,
    max_bytes: usize,
    cancel: &CancellationToken,
    consume: impl FnMut(&[u8]),
) -> io::Result<Option<NativeFileState>> {
    let identity_before = native_file_identity(&file)?;
    let expected_len = usize::try_from(metadata_before.len()).unwrap_or(usize::MAX);
    if expected_len > max_bytes {
        return Ok(None);
    }

    let Some(bytes_read) =
        read_bounded_chunks(&mut file, expected_len, max_bytes, cancel, consume)?
    else {
        return Ok(None);
    };

    let metadata_after = file.metadata()?;
    let identity_after = native_file_identity(&file)?;
    if bytes_read != expected_len
        || native_file_metadata_changed(&metadata_before, &metadata_after)
        || identity_before != identity_after
    {
        return Ok(None);
    }
    Ok(Some(NativeFileState {
        metadata: metadata_before,
        identity: identity_before,
    }))
}

fn read_bounded_chunks(
    reader: &mut impl std::io::Read,
    expected_len: usize,
    max_bytes: usize,
    cancel: &CancellationToken,
    mut consume: impl FnMut(&[u8]),
) -> io::Result<Option<usize>> {
    // Small files should not allocate a full transfer block. Grow if the file
    // grows, but never retain a second file-sized buffer.
    let capacity = expected_len
        .saturating_add(1)
        .clamp(32, FILE_READ_CHUNK_SIZE)
        .min(max_bytes.saturating_add(1));
    let mut scratch = vec![0u8; capacity];
    let mut total = 0usize;
    loop {
        check_file_system_cancelled(cancel)?;
        let len = scratch
            .len()
            .min(max_bytes.saturating_sub(total).saturating_add(1));
        let read = match reader.read(&mut scratch[..len]) {
            Ok(0) => return Ok(Some(total)),
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if read > max_bytes.saturating_sub(total) {
            return Ok(None);
        }
        consume(&scratch[..read]);
        total += read;
        if read == scratch.len() && scratch.len() < FILE_READ_CHUNK_SIZE && total < max_bytes {
            scratch.resize((scratch.len() * 2).min(FILE_READ_CHUNK_SIZE), 0);
        }
    }
}

fn native_file_metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || before.created().ok() != after.created().ok()
        || before.is_file() != after.is_file()
        || before.is_dir() != after.is_dir()
        || before.is_symlink() != after.is_symlink()
        || platform_file_metadata_changed(before, after)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NativeFileIdentity {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

fn native_file_identity(
    file: &std::fs::File,
) -> io::Result<NativeFileIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx};

    let mut information = MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: `file` owns a valid handle and `information` points to writable,
    // correctly sized storage for the duration of the call.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileIdInfo,
            information.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful call initialized the complete structure.
    let information = unsafe { information.assume_init() };
    Ok(NativeFileIdentity {
        volume_serial_number: information.VolumeSerialNumber,
        file_id: information.FileId.Identifier,
    })
}

fn platform_file_metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    before.file_attributes() != after.file_attributes()
        || before.creation_time() != after.creation_time()
        || before.last_write_time() != after.last_write_time()
}

fn is_changed_file_race_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
    )
}

fn metadata_following_links(path: &Path) -> io::Result<(std::fs::Metadata, bool)> {
    let _capture = codex_file_system::guard_patch_read(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_symlink() {
        return Ok((metadata, false));
    }

    // Preserve a known link entry when only its target is absent. Other
    // target errors (notably permission/cycle errors) remain errors.
    match std::fs::metadata(path) {
        Ok(metadata) => Ok((metadata, true)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((metadata, true)),
        Err(error) => Err(error),
    }
}

fn file_metadata(metadata: &std::fs::Metadata, is_symlink: bool) -> FileMetadata {
    FileMetadata {
        is_directory: metadata.is_dir(),
        is_file: metadata.is_file(),
        is_symlink,
        size: metadata.len(),
        created_at_ms: metadata.created().ok().map_or(0, system_time_to_unix_ms),
        modified_at_ms: metadata.modified().ok().map_or(0, system_time_to_unix_ms),
    }
}

pub(crate) async fn read_file_payload_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if metadata_len > max_bytes {
        return Err(file_too_large_error(max_bytes));
    }
    let mut bytes = Vec::with_capacity(metadata_len as usize);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > max_bytes {
        return Err(file_too_large_error(max_bytes));
    }
    Ok(bytes)
}

fn remove_sync(
    path: &Path,
    options: RemoveOptions,
    before_remove: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if options.force && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    before_remove()?;
    let file_type = metadata.file_type();
    let result = if file_type.is_symlink_dir() {
        std::fs::remove_dir(path)
    } else if file_type.is_dir() {
        if options.recursive {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_dir(path)
        }
    } else {
        std::fs::remove_file(path)
    };
    finish_remove(path, options.force, result)
}

fn finish_remove(path: &Path, force: bool, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if force && error.kind() == io::ErrorKind::NotFound => {
            // Recursive deletion can report a missing child while the root
            // remains. Check only this failure path, without retrying deletion
            // against a potentially recreated object.
            match std::fs::symlink_metadata(path) {
                Err(absence) if absence.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            }
        }
        result => result,
    }
}

fn directory_entry(
    name: std::ffi::OsString,
    metadata: Option<&std::fs::Metadata>,
    is_symlink: Option<bool>,
    error: Option<&io::Error>,
) -> io::Result<Option<ReadDirectoryEntry>> {
    // A display approximation must never become another entry's identity.
    let file_name = name.into_string().map_err(|name| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("directory entry has an unrepresentable native name: {name:?}"),
        )
    })?;
    if let Some(error) = error
        && !(is_symlink == Some(true) && error.kind() == io::ErrorKind::NotFound)
    {
        return Err(io::Error::new(error.kind(), format!("cannot classify directory entry {file_name:?}: {error}")));
    }
    Ok(Some(ReadDirectoryEntry {
        file_name,
        is_directory: metadata.is_some_and(std::fs::Metadata::is_dir),
        is_file: metadata.is_some_and(std::fs::Metadata::is_file),
    }))
}

fn read_directory_for_walk<'a>(
    path: &'a PathUri,
    max_entries: usize,
    include_metadata: bool,
    sandbox: Option<&'a FileSystemSandboxContext>,
    no_follow: bool,
) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
    Box::pin(async move {
        let _ = sandbox;
        if max_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bounded directory read limit must be greater than zero",
            ));
        }
        // An opaque parent can contain Unicode children too. Their labels
        // cannot always be joined, so retain native child locators. The
        // reserved prefix check adds no parse/allocation for ordinary roots.
        let native_children = path.encoded_path().starts_with("/%00/bad/path/");
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            if no_follow {
                check_file_system_cancelled(&cancel)?;
                let (pinned, below) = match pinned_walk_root_for(path.as_path()) {
                    // The walk holds the root chain (rename/delete denied), so
                    // re-check it through those handles and pin only the
                    // components below the root, with the same checks.
                    Some(pinned) => codex_file_system::validate_pinned_directories(&pinned.handles)
                        .and_then(|()| {
                            let base = pinned.handles.last().ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidInput, "walk has no pinned root")
                            })?;
                            codex_file_system::lock_directory_components_below(
                                &pinned.root,
                                base,
                                path.as_path(),
                            )
                        })
                        .map(|below| (Some(pinned), below))
                        .map_err(|error| refused_walk_directory_error(path.as_path(), error))?,
                    None => (
                        None,
                        codex_file_system::lock_directory_chain(path.as_path())
                            .map_err(|error| refused_walk_directory_error(path.as_path(), error))?,
                    ),
                };
                let ancestors = pinned
                    .as_ref()
                    .map_or(&[][..], |pinned| pinned.handles.as_slice());
                let mut chain = below.iter().rev().chain(ancestors.iter().rev());
                let leaf = chain
                    .next()
                    .ok_or_else(|| io::Error::other("walk directory was not pinned"))?;
                let parent = chain.next();
                // ReOpenFile requires a CreateFile-origin handle; directory
                // chain members opened relative to their parent use NtCreateFile.
                let directory =
                    codex_file_system::open_pinned_directory_for_listing(path.as_path(), parent)?;
                if parent.is_none()
                    && native_file_identity(leaf)? != native_file_identity(&directory)?
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "walk root changed while opening its directory listing",
                    ));
                }
                return read_pinned_walk_directory(
                    &directory,
                    path.as_path(),
                    native_children,
                    max_entries,
                    include_metadata,
                    &cancel,
                );
            }
            read_directory_sync(
                path.as_path(),
                Some(max_entries),
                &cancel,
                true,
                |name, metadata, is_symlink, error| {
                    use std::os::windows::fs::FileTypeExt;
                    // A followed link whose target is absent is neither a file
                    // nor a directory, so the walker skips it as it always has;
                    // other failures keep their exact path.
                    let absent_target = is_symlink == Some(true)
                        && error.is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
                    let snapshot = match metadata {
                        Some(metadata) => {
                            let is_symlink = is_symlink.unwrap_or_else(|| metadata.is_symlink());
                            WalkEntryMetadata {
                                is_directory: metadata.is_dir()
                                    || metadata.file_type().is_symlink_dir(),
                                is_file: metadata.is_file()
                                    || metadata.file_type().is_symlink_file(),
                                is_symlink,
                                details: include_metadata.then(|| {
                                    Box::new(codex_file_system::WalkFileMetadata {
                                        size: metadata.len(),
                                        created_at_ms: metadata
                                            .created()
                                            .ok()
                                            .map(system_time_to_unix_ms),
                                        modified_at_ms: metadata
                                            .modified()
                                            .ok()
                                            .map(system_time_to_unix_ms),
                                        readonly: Some(metadata.permissions().readonly()),
                                        is_symlink,
                                    })
                                }),
                            }
                        }
                        None if absent_target => WalkEntryMetadata {
                            is_directory: false,
                            is_file: false,
                            is_symlink: true,
                            details: None,
                        },
                        None => {
                            return Ok(Some(WalkDirectoryEntry::Error {
                                path: PathUri::from_host_native_path(path.as_path().join(&name))?,
                                message: error.map_or_else(
                                    || "entry metadata unavailable".into(),
                                    ToString::to_string,
                                ),
                            }));
                        }
                    };
                    walk_directory_entry(path.as_path(), name, native_children, snapshot).map(Some)
                },
            )
        })
        .await
    })
}

fn walk_directory_entry(
    path: &Path,
    name: std::ffi::OsString,
    native_children: bool,
    metadata: WalkEntryMetadata,
) -> io::Result<WalkDirectoryEntry> {
    let file_name = name.to_str();
    let Some(unicode_name) = file_name.filter(|_| !native_children) else {
        let entry = codex_file_system::NativeWalkDirectoryEntry {
            path: PathUri::from_host_native_path(path.join(&name))?,
            file_name: name.to_string_lossy().into_owned(),
            name_is_lossless: file_name.is_some(),
            metadata: Some(metadata),
        };
        return Ok(WalkDirectoryEntry::NativeEntry(Box::new(entry)));
    };
    Ok(WalkDirectoryEntry::Entry {
        file_name: unicode_name.to_owned(),
        metadata: Some(metadata),
    })
}

fn read_pinned_walk_directory(
    directory: &std::fs::File,
    path: &Path,
    native_children: bool,
    max_entries: usize,
    include_metadata: bool,
    cancel: &CancellationToken,
) -> io::Result<ReadDirectoryOutcome<WalkDirectoryEntry>> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem as win32;

    check_file_system_cancelled(cancel)?;

    const NAME_OFFSET: usize = std::mem::offset_of!(win32::FILE_FULL_DIR_INFO, FileName);
    let invalid_record =
        || io::Error::new(io::ErrorKind::InvalidData, "invalid directory enumeration record");
    // FILE_FULL_DIR_INFO records require 8-byte alignment and hold native UTF-16.
    let mut buffer = [0u64; 2048];
    let mut entries = Vec::new();
    let mut kind = win32::FileFullDirectoryRestartInfo;
    loop {
        check_file_system_cancelled(cancel)?;
        // SAFETY: the buffer is aligned, initialized and writable for its
        // entire length; the synchronous call does not retain its pointer.
        let ok = unsafe {
            win32::GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                kind,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            // An empty volume root can report FILE_NOT_FOUND on its first query.
            if error.raw_os_error().is_some_and(|code| {
                matches!(code as u32, ERROR_FILE_NOT_FOUND | ERROR_NO_MORE_FILES)
            }) {
                return Ok(ReadDirectoryOutcome {
                    entries_examined: entries.len(),
                    entries,
                    limit_reached: false,
                });
            }
            return Err(error);
        }
        kind = win32::FileFullDirectoryInfo;
        // SAFETY: u8 can read the initialized buffer's entire byte representation.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), std::mem::size_of_val(&buffer))
        };
        let mut offset = 0;
        loop {
            check_file_system_cancelled(cancel)?;
            let remaining = bytes
                .get(offset..)
                .filter(|bytes| bytes.len() >= std::mem::size_of::<win32::FILE_FULL_DIR_INFO>())
                .ok_or_else(invalid_record)?;
            // SAFETY: enough initialized bytes are present for the integer-only
            // structure, including its one-unit trailing member.
            let info = unsafe {
                remaining
                    .as_ptr()
                    .cast::<win32::FILE_FULL_DIR_INFO>()
                    .read_unaligned()
            };
            let next = info.NextEntryOffset as usize;
            let end = if next == 0 { remaining.len() } else { next };
            let name_bytes = info.FileNameLength as usize;
            if next % 8 != 0
                || end > remaining.len()
                || name_bytes == 0
                || name_bytes % 2 != 0
                || name_bytes > end.saturating_sub(NAME_OFFSET)
            {
                return Err(invalid_record());
            }
            // SAFETY: bounds are checked above, and both the record and the
            // UTF-16 member offset are aligned for u16.
            let name = unsafe {
                std::slice::from_raw_parts(
                    remaining.as_ptr().add(NAME_OFFSET).cast::<u16>(),
                    name_bytes / 2,
                )
            };
            // Skip Win32's virtual current and parent entries as std::fs does.
            if !matches!(name, [46] | [46, 46]) {
                let attributes = info.FileAttributes;
                let is_directory = attributes & win32::FILE_ATTRIBUTE_DIRECTORY != 0;
                // MS-FSA FileFullDirectoryInformation returns a reparse tag in
                // EaSize for reparse records. Match std's name-surrogate test.
                let is_symlink = attributes & win32::FILE_ATTRIBUTE_REPARSE_POINT != 0
                    && info.EaSize & 0x2000_0000 != 0;
                let snapshot = WalkEntryMetadata {
                    is_directory,
                    is_file: !is_directory,
                    is_symlink,
                    details: include_metadata.then(|| {
                        Box::new(codex_file_system::WalkFileMetadata {
                            size: info.EndOfFile as u64,
                            created_at_ms: Some(filetime_to_unix_ms(info.CreationTime)),
                            modified_at_ms: Some(filetime_to_unix_ms(info.LastWriteTime)),
                            readonly: Some(attributes & win32::FILE_ATTRIBUTE_READONLY != 0),
                            is_symlink,
                        })
                    }),
                };
                entries.push(walk_directory_entry(
                    path,
                    std::ffi::OsString::from_wide(name),
                    native_children,
                    snapshot,
                )?);
                if entries.len() == max_entries {
                    return Ok(ReadDirectoryOutcome {
                        entries,
                        entries_examined: max_entries,
                        limit_reached: true,
                    });
                }
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
}

fn filetime_to_unix_ms(ticks: i64) -> i64 {
    // FILETIME counts signed 100 ns intervals from the Windows epoch. Use
    // truncation toward zero, as for the std metadata path before 1970.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    ((i128::from(ticks) - UNIX_EPOCH_TICKS) / 10_000) as i64
}

/// Root chain pinned by one no-follow walk for its whole duration.
struct PinnedWalkRoot {
    root: PathBuf,
    handles: Vec<std::fs::File>,
}

/// Walks currently holding a pinned root. Entries are weak: a walk that ends
/// or is cancelled releases its handles, and later reads no longer find it.
static PINNED_WALK_ROOTS: std::sync::Mutex<Vec<std::sync::Weak<PinnedWalkRoot>>> =
    std::sync::Mutex::new(Vec::new());

async fn pin_walk_root(path: &PathUri) -> Option<Arc<PinnedWalkRoot>> {
    let root = path.to_abs_path().ok()?.as_path().to_path_buf();
    let pinned_root = root.clone();
    let handles = tokio::task::spawn_blocking(move || {
        codex_file_system::lock_directory_chain(&pinned_root)
    })
    .await
    .ok()?
    .ok()?;
    let pinned = Arc::new(PinnedWalkRoot { root, handles });
    let mut roots = PINNED_WALK_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    roots.retain(|root| root.strong_count() > 0);
    roots.push(Arc::downgrade(&pinned));
    Some(pinned)
}

/// The deepest live pinned walk root containing `path`, if any.
fn pinned_walk_root_for(path: &Path) -> Option<Arc<PinnedWalkRoot>> {
    PINNED_WALK_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter(|pinned| path.starts_with(&pinned.root))
        .max_by_key(|pinned| pinned.root.components().count())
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

/// The no-follow guard refuses links and non-directories as PermissionDenied,
/// which reads like a sandbox denial. Classify a refused directory itself with
/// a query that does not follow it; ancestor and access failures are unchanged.
fn refused_walk_directory_error(path: &Path, error: io::Error) -> io::Error {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if error.kind() != io::ErrorKind::PermissionDenied {
        return error;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a symlink or reparse point; links are not followed or listed",
            )
        }
        Ok(metadata) if !metadata.is_dir() => {
            io::Error::new(io::ErrorKind::NotADirectory, "path is not a directory")
        }
        _ => error,
    }
}

// Bound the shortlist and the resulting wire response independently. Native
// basenames are much smaller on supported filesystems, which leaves room for
// the cursor's path and instance binding in its separate encoded-size cap.
const MAX_PAGE_NAME_BYTES: usize = 4096;
const MAX_PAGE_TOTAL_NAME_BYTES: usize = 1024 * 1024;

fn directory_page_cursor_binding(path: &PathUri) -> [u8; 32] {
    use sha2::Digest as _;

    static INSTANCE: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);
    let mut hash = sha2::Sha256::new();
    hash.update(INSTANCE.as_bytes());
    hash.update(path.as_str().as_bytes());
    hash.finalize().into()
}

fn decode_directory_page_cursor(cursor: &str, binding: &[u8; 32]) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid directory page cursor");
    let token = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let name = token.strip_prefix(binding.as_slice()).ok_or_else(invalid)?;
    if name.is_empty() || name.len() > MAX_PAGE_NAME_BYTES {
        return Err(invalid());
    }
    // The name is only a lexicographic lower bound; it is never joined to a path.
    String::from_utf8(name.to_vec()).map_err(|_| invalid())
}

fn encode_directory_page_cursor(binding: &[u8; 32], name: &str) -> String {
    let mut token = Vec::with_capacity(binding.len() + name.len());
    token.extend_from_slice(binding);
    token.extend_from_slice(name.as_bytes());
    URL_SAFE_NO_PAD.encode(token)
}

fn read_directory_page_sync(
    path: &Path,
    limit: usize,
    after: Option<&str>,
    binding: &[u8; 32],
    cancel: &CancellationToken,
) -> io::Result<ReadDirectoryPage> {
    check_file_system_cancelled(cancel)?;
    // Native enumeration order is unspecified. Rescan without a held directory
    // snapshot, retaining only the smallest limit + 1 names after the cursor.
    // Classify only emitted candidates, not the entire directory on each page.
    let mut candidates = BTreeMap::<String, std::fs::DirEntry>::new();
    for entry in std::fs::read_dir(path)? {
        check_file_system_cancelled(cancel)?;
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            // An unrepresentable filename has no wire entry or cursor position.
            continue;
        };
        if after.is_some_and(|after| name.as_str() <= after) {
            continue;
        }
        if name.len() > MAX_PAGE_NAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory entry name exceeds the page name limit",
            ));
        }
        if candidates.len() > limit
            && candidates
                .last_key_value()
                .is_some_and(|(last, _)| name.as_str() >= last.as_str())
        {
            continue;
        }
        let _ = candidates.insert(name, entry);
        if candidates.len() > limit + 1 {
            let _ = candidates.pop_last();
        }
    }

    let mut has_more = candidates.len() > limit;
    let mut entries = Vec::with_capacity(candidates.len().min(limit));
    let mut last_name = None;
    let mut bytes = 0;
    for (name, entry) in candidates.into_iter().take(limit) {
        check_file_system_cancelled(cancel)?;
        if bytes + name.len() > MAX_PAGE_TOTAL_NAME_BYTES {
            has_more = true;
            break;
        }
        bytes += name.len();
        let (is_symlink, metadata) = directory_entry_metadata(&entry, true);
        if let Some(entry) = directory_entry(name.clone().into(), metadata.as_ref().ok(), is_symlink, metadata.as_ref().err())? {
            entries.push(entry);
        }
        last_name = Some(name);
    }
    Ok(ReadDirectoryPage {
        entries,
        next_cursor: last_name
            .filter(|_| has_more)
            .map(|name| encode_directory_page_cursor(binding, &name)),
    })
}

fn directory_entry_metadata(
    entry: &std::fs::DirEntry,
    follow_symlinks: bool,
) -> (Option<bool>, io::Result<std::fs::Metadata>) {
    // Windows DirEntry metadata describes the link itself. Only legacy or
    // explicitly following consumers may query a link's target.
    let is_symlink = entry
        .file_type()
        .ok()
        .map(|file_type| file_type.is_symlink());
    let metadata = match (follow_symlinks, is_symlink) {
        (true, Some(true) | None) => std::fs::metadata(entry.path()),
        _ => entry.metadata(),
    };
    (is_symlink, metadata)
}

fn read_directory_sync<T>(
    path: &Path,
    max_entries: Option<usize>,
    cancel: &CancellationToken,
    follow_symlinks: bool,
    mut classify: impl FnMut(
        std::ffi::OsString,
        Option<&std::fs::Metadata>,
        Option<bool>,
        Option<&io::Error>,
    ) -> io::Result<Option<T>>,
) -> io::Result<ReadDirectoryOutcome<T>> {
    check_file_system_cancelled(cancel)?;
    let mut entries = Vec::new();
    let mut entries_examined = 0;
    let mut read_dir = std::fs::read_dir(path)?;
    while max_entries.is_none_or(|limit| entries_examined < limit) {
        check_file_system_cancelled(cancel)?;
        let Some(entry) = read_dir.next() else {
            return Ok(ReadDirectoryOutcome {
                entries,
                entries_examined,
                limit_reached: false,
            });
        };
        let entry = entry?;
        entries_examined += 1;
        let (is_symlink, metadata) = directory_entry_metadata(&entry, follow_symlinks);
        if let Some(entry) = classify(
            entry.file_name(),
            metadata.as_ref().ok(),
            is_symlink,
            metadata.as_ref().err(),
        )? {
            entries.push(entry);
        }
    }
    Ok(ReadDirectoryOutcome {
        entries,
        entries_examined,
        limit_reached: true,
    })
}

fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    source_root: &Path,
    cancel: &CancellationToken,
) -> io::Result<()> {
    // An invalid destination is a request error that precedes every
    // destination effect, so it carries no partial-copy recovery context.
    reject_destination_in_source(target, source_root)?;
    let mut progress = codex_file_system::CopyFailure {
        completed_entries: 0,
        target_may_have_changed: false,
        destination: target.display().to_string(),
        cause: String::new(),
    };
    copy_dir_recursive_with_progress(source, target, source_root, cancel, &mut progress).map_err(
        |error| {
            progress.cause = error.to_string();
            io::Error::new(error.kind(), progress)
        },
    )
}

fn copy_dir_recursive_with_progress(
    source: &Path,
    target: &Path,
    source_root: &Path,
    cancel: &CancellationToken,
    progress: &mut codex_file_system::CopyFailure,
) -> io::Result<()> {
    progress.target_may_have_changed = false;
    check_file_system_cancelled(cancel)?;
    reject_destination_in_source(target, source_root)?;
    check_file_system_cancelled(cancel)?;
    let existed = target.try_exists()?;
    progress.target_may_have_changed = !existed;
    std::fs::create_dir_all(target)?;
    progress.completed_entries += u64::from(!existed);
    progress.target_may_have_changed = false;
    for entry in std::fs::read_dir(source)? {
        check_file_system_cancelled(cancel)?;
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            copy_dir_recursive_with_progress(
                &source_path,
                &target_path,
                source_root,
                cancel,
                progress,
            )?;
        } else if file_type.is_file() {
            reject_destination_in_source(&target_path, source_root)?;
            check_file_system_cancelled(cancel)?;
            progress.target_may_have_changed = true;
            std::fs::copy(&source_path, &target_path)?;
            progress.completed_entries += 1;
            progress.target_may_have_changed = false;
        } else if file_type.is_symlink() {
            check_file_system_cancelled(cancel)?;
            progress.target_may_have_changed = true;
            copy_symlink(&source_path, &target_path)?;
            progress.completed_entries += 1;
            progress.target_may_have_changed = false;
        }
    }
    check_file_system_cancelled(cancel)
}

fn reject_destination_in_source(destination: &Path, source_root: &Path) -> io::Result<()> {
    let destination = resolve_existing_path(destination)?;
    if destination.starts_with(source_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fs/copy cannot copy a directory to itself or one of its descendants",
        ));
    }
    Ok(())
}

pub(crate) fn resolve_existing_path(path: &Path) -> io::Result<PathBuf> {
    let mut unresolved_suffix = Vec::new();
    let mut existing_path = path;
    loop {
        match std::fs::symlink_metadata(existing_path) {
            Ok(_) => break, // Even a dangling link is an existing directory entry.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let Some(file_name) = existing_path.file_name() else {
            break;
        };
        unresolved_suffix.push(file_name.to_os_string());
        let Some(parent) = existing_path.parent() else {
            break;
        };
        existing_path = parent;
    }

    let mut resolved = std::fs::canonicalize(existing_path)?;
    for file_name in unresolved_suffix.iter().rev() {
        resolved.push(file_name);
    }
    Ok(resolved)
}

fn copy_symlink(source: &Path, target: &Path) -> io::Result<()> {
    let link_target = std::fs::read_link(source)?;

    {
        if symlink_points_to_directory(source)? {
            std::os::windows::fs::symlink_dir(&link_target, target)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target)
        }
    }
}

fn symlink_points_to_directory(source: &Path) -> io::Result<bool> {
    use std::os::windows::fs::FileTypeExt;

    Ok(std::fs::symlink_metadata(source)?
        .file_type()
        .is_symlink_dir())
}

fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    let millis = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i128,
        Err(error) => -(error.duration().as_millis() as i128),
    };
    millis.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(all(test, windows))]
mod directory_page_tests {
    use super::*;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn contract_audit_page_skips_a_native_name_that_cannot_be_sent_over_the_wire() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let malformed_name = std::ffi::OsString::from_wide(&[b'b'.into(), 0xd800]);
        std::fs::write(dir.path().join(malformed_name), [])?;
        std::fs::write(dir.path().join("a"), [])?;
        std::fs::write(dir.path().join("c"), [])?;
        let binding = [0; 32];
        let cancel = CancellationToken::new();
        let first = read_directory_page_sync(dir.path(), 1, None, &binding, &cancel)?;
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].file_name, "a");
        let cursor = first.next_cursor.as_deref().expect("another page");
        let after = decode_directory_page_cursor(cursor, &binding)?;
        let last = read_directory_page_sync(dir.path(), 1, Some(&after), &binding, &cancel)?;
        assert_eq!(last.entries.len(), 1);
        assert_eq!(last.entries[0].file_name, "c");
        assert_eq!(last.next_cursor, None);
        Ok(())
    }
}
