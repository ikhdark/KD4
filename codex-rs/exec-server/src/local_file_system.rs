//! The local filesystem facade that delegates to the direct backend, with its capped and cancellable regular-file read.

mod direct;
mod directory_entries;
mod directory_page;
mod mutations;
mod patch_parents_lease;
mod snapshot;
mod walk;

use codex_file_system::FileSystemDiscoveryIdentity;
use codex_file_system::NativeFileIdentity;
use codex_file_system::native_file_identity;
use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_file_system::RegularFileRead;
use codex_utils_path_uri::PathUri;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::io;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::ExecutorFileSystem;
use crate::ExecutorFileSystemFuture;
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
use directory_entries::directory_entry;
use directory_entries::directory_entry_metadata;
use directory_entries::read_directory_sync;
use patch_parents_lease::LocalPatchParentsLease;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn file_too_large_error(max_bytes: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("file is too large to read: {max_bytes}-byte read response limit"),
    )
}

pub static LOCAL_FS: LazyLock<Arc<dyn ExecutorFileSystem>> =
    LazyLock::new(|| -> Arc<dyn ExecutorFileSystem> { Arc::new(LocalFileSystem::unsandboxed()) });

#[derive(Clone, Default)]
pub(crate) struct DirectFileSystem;

#[derive(Clone, Default)]
pub struct LocalFileSystem {
    unsandboxed: DirectFileSystem,
    discovery_identity: FileSystemDiscoveryIdentity,
}

impl LocalFileSystem {
    pub fn unsandboxed() -> Self {
        Self::default()
    }

    // Sandbox policy metadata never selects a helper or restricted backend.
    // Keep only the public filesystem's operations here; the direct backend
    // also supplies internal walk primitives under that same local policy.
    fn direct(&self) -> &dyn ExecutorFileSystem {
        &self.unsandboxed
    }

    pub(crate) async fn read_regular_file_capped(
        &self,
        path: &PathUri,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<RegularFileRead> {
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
}

impl ExecutorFileSystem for LocalFileSystem {
    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        self.direct().create_patch_parents(path, None)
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
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        self.direct().read_directory_page(path, options, None)
    }

    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [codex_file_system::FileSystemLookup],
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<codex_file_system::FileSystemLookupResult>> {
        self.direct().lookup_batch(requests, None)
    }

    fn read_file_range<'a>(
        &'a self,
        path: &'a PathUri,
        start: u64,
        len: usize,
        expected_revision: Option<&'a str>,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileRangeRead> {
        self.direct().read_file_range(path, start, len, expected_revision, None)
    }

    fn checksum_file<'a>(
        &'a self,
        path: &'a PathUri,
        include_text_diagnostics: bool,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<codex_file_system::FileDigest>> {
        self.direct().checksum_file(path, include_text_diagnostics, None)
    }

    fn first_regular_file<'a>(
        &'a self,
        candidates: &'a [PathUri],
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<PathUri>> {
        self.direct().first_regular_file(candidates, None)
    }

    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        self.direct().mutate_file_if_matches(path, expected, replacement, None)
    }

    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: codex_file_system::FileMutationRetention,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        self.direct().mutate_file_if_matches_with_retention(
            path,
            expected,
            replacement,
            retention,
            None,
        )
    }

    fn uses_host_native_paths(&self) -> bool {
        true
    }

    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        self.direct().directory_case_sensitive(path, None)
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        self.direct().canonicalize(path, None)
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        self.direct().read_file(path, None)
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        self.direct().read_file_bounded(path, max_bytes, None)
    }

    fn read_file_bounded_with_source<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        self.direct().read_file_bounded_with_source(path, max_bytes, None)
    }

    fn read_file_bounded_no_follow<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<(Vec<u8>, Option<PathBuf>)>> {
        self.direct().read_file_bounded_no_follow(path, max_bytes, None)
    }

    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        self.direct().read_file_bounded_confined(path, root, max_bytes, None)
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        self.direct().read_file_stream(path, None)
    }

    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        self.direct().read_file_metadata_stream(path, None)
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        self.direct().write_file(path, contents, None)
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        self.direct().create_directory(path, options, None)
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        self.direct().get_metadata(path, None)
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        self.direct().read_directory(path, None)
    }

    fn read_directory_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome> {
        self.direct().read_directory_bounded(path, max_entries, None)
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        self.direct().walk(path, options, None)
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        self.direct().remove(path, options, None)
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        _sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        self.direct().copy(source_path, destination_path, options, None)
    }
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

fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    let millis = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i128,
        Err(error) => -(error.duration().as_millis() as i128),
    };
    millis.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}
