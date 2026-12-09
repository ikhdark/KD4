use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::File;
use std::fs::FileTimes;
use std::fs::Permissions;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::TYPED_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::normalize_rollout_v2;
use tokio::io::AsyncBufReadExt;

use crate::payload_artifact::HydratedRecord;

const COMPRESSED_SUFFIX: &str = ".zst";
const COMPRESSED_READER_BATCH_RECORDS: usize = 64;
const RAW_READER_STEP_BYTES: usize = 256 * 1024;
const MAX_OPEN_RETRIES: usize = 3;
const OPEN_ROLLOUT_LINE_READER_RETRY_DELAY: Duration = Duration::from_millis(50);
const TEMP_SUFFIX: &str = ".tmp";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A shared maintenance lifetime. Last-owner release stops new work in any pass;
/// an already accepted file transaction is joined, never aborted.
pub struct RolloutCompressionWorker {
    stop: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
    runtime: tokio::runtime::Handle,
}

impl Drop for RolloutCompressionWorker {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            self.runtime.spawn(async move {
                if let Err(error) = task.await {
                    tracing::warn!(%error, "rollout compression owner failed");
                }
            });
        }
    }
}

/// Register one maintenance worker per live normalized home, without retaining
/// abandoned homes in a strong process-global registry.
pub fn spawn_rollout_compression_worker(
    codex_home: PathBuf,
) -> Option<std::sync::Arc<RolloutCompressionWorker>> {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::sync::Weak;
    static WORKERS: OnceLock<
        Mutex<std::collections::HashMap<PathBuf, Weak<RolloutCompressionWorker>>>,
    > = OnceLock::new();
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let home = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&codex_home)
        .map(|path| path.to_path_buf())
        .unwrap_or(codex_home);
    let mut workers = WORKERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    workers.retain(|_, worker| worker.strong_count() > 0);
    if let Some(worker) = workers.get(&home).and_then(Weak::upgrade) {
        return Some(worker);
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = worker::spawn(&runtime, home.clone(), stopped);
    let worker = Arc::new(RolloutCompressionWorker {
        stop,
        task: Some(task),
        runtime,
    });
    workers.insert(home, Arc::downgrade(&worker));
    Some(worker)
}

/// Returns the modified time for the existing plain or compressed rollout file.
pub(crate) async fn file_modified_time(path: &Path) -> io::Result<Option<time::OffsetDateTime>> {
    let Some(path) = path::existing_rollout_path(path).await else {
        return Ok(None);
    };
    let meta = tokio::fs::metadata(path).await?;
    let modified = meta.modified().ok();
    Ok(modified.map(time::OffsetDateTime::from))
}

/// Opens a rollout line reader that transparently handles plain `.jsonl` and `.jsonl.zst` files.
///
/// Briefly retries missing files and Windows sharing violations during representation
/// transitions so callers do not need to know which representation is on disk.
pub async fn open_rollout_line_reader(path: &Path) -> io::Result<RolloutLineReader> {
    for _ in 0..MAX_OPEN_RETRIES {
        match reader::open_once(path).await {
            Ok(reader) => return Ok(reader),
            Err(err) if is_retryable_open_error(&err) => {
                tokio::time::sleep(OPEN_ROLLOUT_LINE_READER_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
    reader::open_once(path).await
}

fn is_retryable_open_error(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION can occur while another handle replaces a rollout.
    // Do not retry ordinary access-denied errors such as a persistent ACL failure.
    error.kind() == io::ErrorKind::NotFound || (cfg!(windows) && error.raw_os_error() == Some(32))
}


/// Shared per-rollout lock held while an append handle remains open.
///
/// Compression takes the corresponding exclusive lock before inspecting or
/// replacing either physical representation.
pub(crate) struct RolloutAppendLock {
    _file: File,
}

/// Owns archive/unarchive decisions across both physical collections. Keep this
/// guard through lookups and movement (or an artifact reclamation decision).
pub async fn lock_rollout_moves(codex_home: &Path) -> io::Result<File> {
    try_lock_rollout_moves(codex_home).await?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "rollout movement is busy; retry after the current operation",
        )
    })
}

/// Reclamation is optional: skip it when another owner can change locations.
pub async fn try_lock_rollout_moves(codex_home: &Path) -> io::Result<Option<File>> {
    let home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = open_lock_file(&home.join("rollout-moves.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error.into()),
        }
    })
    .await
    .map_err(io::Error::other)?
}

/// Moves the current physical rollout representation while excluding compression.
/// Both locations are exclusively owned; callers must first close live writers.
pub async fn move_rollout_to_directory(path: &Path, directory: &Path) -> io::Result<PathBuf> {
    move_rollout_to_directory_with_owner(path, directory, None).await
}

pub async fn move_rollout_to_directory_with_owner(
    path: &Path,
    directory: &Path,
    owner: Option<File>,
) -> io::Result<PathBuf> {
    let path = path.to_path_buf();
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let home = path
            .ancestors()
            .find(|ancestor| {
                ancestor.file_name().is_some_and(|name| {
                    name == crate::SESSIONS_SUBDIR || name == crate::ARCHIVED_SESSIONS_SUBDIR
                })
            })
            .and_then(Path::parent)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "rollout move source is outside session storage",
                )
            })?;
        // Owned by the blocking mover even when its async caller is cancelled.
        let _move_owner = match owner {
            Some(owner) => owner,
            None => {
                let owner = open_lock_file(&home.join("rollout-moves.lock"))?;
                owner.try_lock().map_err(io::Error::from)?;
                owner
            }
        };
        let plain_path = plain_rollout_path(&path);
        let parent = plain_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no parent")
        })?;
        let plain_path =
            std::fs::canonicalize(parent)?.join(plain_path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
            })?);
        std::fs::create_dir_all(&directory)?;
        let lock_directory = std::fs::canonicalize(&directory)?;
        let plain_destination = lock_directory.join(plain_path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
        })?);
        if plain_path == plain_destination {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rollout move has identical endpoints",
            ));
        }
        // Stable ordering prevents inverse relocations from deadlocking.
        let mut lock_paths = [&plain_path, &plain_destination];
        lock_paths.sort();
        let first_lock = open_rollout_lock_file(lock_paths[0])?;
        first_lock.try_lock().map_err(io::Error::from)?;
        let second_lock = open_rollout_lock_file(lock_paths[1])?;
        second_lock.try_lock().map_err(io::Error::from)?;
        let compressed_source = path::compressed_rollout_path(&plain_path);
        let current_source = if plain_path.try_exists()? {
            &plain_path
        } else {
            &compressed_source
        };
        let mut duplicate = None;
        // The pathname checks only select files. Equality is established on
        // descriptors that stay open, so the removal below can be bound to the
        // very objects that were compared.
        let mut source_handle: Option<File> = None;
        let mut duplicate_handles: Vec<(PathBuf, File)> = Vec::new();
        for destination in [
            &plain_destination,
            &path::compressed_rollout_path(&plain_destination),
        ] {
            if destination.try_exists()? {
                let source_file = match source_handle.take() {
                    Some(file) => file,
                    None => open_rollout_duplicate(current_source)?,
                };
                std::io::Seek::rewind(&mut &source_file)?;
                let destination_file = open_rollout_duplicate(destination)?;
                if !rollouts_have_identical_bytes(
                    (current_source, &source_file),
                    (destination, &destination_file),
                )? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("conflicting rollout destination: {}", destination.display()),
                    ));
                }
                source_handle = Some(source_file);
                duplicate_handles.push((destination.clone(), destination_file));
                duplicate = Some(destination.clone());
            }
        }
        // The path resolved by discovery may have been compressed while we waited.
        let compressed_path = path::compressed_rollout_path(&plain_path);
        let source = if plain_path.is_file() {
            // A failed materialization cleanup can leave a stale compressed sibling.
            // Remove it before moving the authoritative plain representation.
            match std::fs::remove_file(&compressed_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            plain_path
        } else {
            compressed_path
        };
        if let Some(destination) = duplicate {
            let source_handle = source_handle.ok_or_else(|| {
                io::Error::other("rollout duplicate comparison retained no source descriptor")
            })?;
            // Never discard the only other copy: each destination must still
            // name the object it was compared against.
            for (compared_path, compared) in &duplicate_handles {
                if !rollout_handles_same_identity(&open_rollout_duplicate(compared_path)?, compared)? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "rollout duplicate destination was replaced; source retained: {}",
                            compared_path.display()
                        ),
                    ));
                }
            }
            // Remove only the file that was compared, not a name substituted since.
            remove_owned_rollout_file(&source, &source_handle)?;
            drop(source_handle);
            drop(duplicate_handles);
            return Ok(destination);
        }
        let file_name = source.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
        })?;
        std::fs::create_dir_all(&directory)?;
        let destination = directory.join(file_name);
        // Publish without clobbering a non-cooperating destination creation.
        // Archive and active collections live on the same filesystem.
        move_rollout_no_replace(&source, &destination)?;
        Ok(destination)
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(windows)]
fn move_rollout_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // No REPLACE_EXISTING or COPY_ALLOWED: an existing target or a sharing
    // violation leaves both directory entries unchanged. A hard-link/unlink
    // move would publish a duplicate before discovering a source delete denial.
    let moved = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            0,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn move_rollout_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::hard_link(source, destination)?;
    std::fs::remove_file(source)
}

/// Open a rollout copy for a duplicate comparison without following a
/// substituted name: the descriptor is validated as an ordinary file, so it is
/// the object that gets read and the object a later removal is bound to.
fn open_rollout_duplicate(path: &Path) -> io::Result<File> {
    open_regular_identity_file(path).map_err(|error| {
        // The identity helper reports non-ordinary files without an OS error code.
        if error.raw_os_error().is_none() && error.kind() == io::ErrorKind::Other {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "rollout duplicate is not an ordinary file; preserving both copies",
            )
        } else {
            error
        }
    })
}

/// Compare the decoded bytes of two opened rollout copies from their current
/// offsets; the paths only select the plain or zstd decoding.
fn rollouts_have_identical_bytes(
    first: (&Path, &File),
    second: (&Path, &File),
) -> io::Result<bool> {
    use std::io::BufRead;
    fn reader<'a>((path, file): (&Path, &'a File)) -> io::Result<Box<dyn BufRead + 'a>> {
        if path.extension().is_some_and(|extension| extension == "zst") {
            Ok(Box::new(std::io::BufReader::new(
                zstd::stream::read::Decoder::new(file)?,
            )))
        } else {
            Ok(Box::new(std::io::BufReader::new(file)))
        }
    }
    let mut first = reader(first)?;
    let mut second = reader(second)?;
    loop {
        let a = first.fill_buf()?;
        let b = second.fill_buf()?;
        if a.is_empty() || b.is_empty() {
            return Ok(a.is_empty() && b.is_empty());
        }
        let count = a.len().min(b.len());
        if a[..count] != b[..count] {
            return Ok(false);
        }
        first.consume(count);
        second.consume(count);
    }
}

/// Open only a regular, non-indirect identity file for storage maintenance.
pub fn open_regular_rollout_identity_file(path: &Path) -> io::Result<File> {
    open_regular_identity_file(path)
}

/// Restore a validated stage without clobbering another copy. An interrupted
/// older hard-link restore may leave both names bound to the same file.
pub fn restore_staged_rollout_no_replace(stage: &Path, original: &Path) -> io::Result<()> {
    if !rollout_files_same_identity(stage, stage)? {
        return Err(io::Error::other("staged rollout identity changed; evidence retained"));
    }
    #[cfg(windows)]
    let result = move_rollout_no_replace(stage, original);
    #[cfg(not(windows))]
    let result = std::fs::hard_link(stage, original);
    match result {
        #[cfg(windows)]
        Ok(()) => return Ok(()),
        #[cfg(not(windows))]
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !rollout_files_same_identity(stage, original)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "rollout restore conflict; both files retained",
        ));
    }
    std::fs::remove_file(stage)
}

/// Identity, not equal content, makes an interrupted hard-link restore safe.
pub fn rollout_files_same_identity(first: &Path, second: &Path) -> io::Result<bool> {
    let first = open_regular_identity_file(first)?;
    let second = open_regular_identity_file(second)?;
    rollout_handles_same_identity(&first, &second)
}

fn open_regular_identity_file(path: &Path) -> io::Result<File> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "rollout identity requires an ordinary file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    validate_regular_identity_file(&file)?;
    // Also reject a substituted symlink on platforms without a no-follow std open.
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "rollout identity path changed to a non-file",
        ));
    }
    Ok(file)
}

fn validate_regular_identity_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other(
                "rollout identity cannot follow a reparse point",
            ));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other(
            "rollout identity requires an ordinary file",
        ));
    }
    Ok(())
}

fn rollout_handles_same_identity(first: &File, second: &File) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
        use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
        let identity = |file: &File| -> io::Result<(u32, u32, u32)> {
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the live file owns the handle; the API initializes info on success.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, info.as_mut_ptr()) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            let info = unsafe { info.assume_init() };
            Ok((
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ))
        };
        Ok(identity(first)? == identity(second)?)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let first = first.metadata()?;
        let second = second.metadata()?;
        Ok((first.dev(), first.ino()) == (second.dev(), second.ino()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(io::Error::other("filesystem identity is unavailable"))
    }
}

/// Settle only the object this compressor published, never a substituted name.
fn remove_owned_rollout_file(path: &Path, published: &File) -> io::Result<()> {
    #[cfg(windows)]
    let current = {
        use std::os::windows::fs::OpenOptionsExt;
        // Exclude rename/delete while checking and deleting this exact handle.
        std::fs::OpenOptions::new()
            .access_mode(0x0001_0080)
            .share_mode(0x0000_0003)
            .custom_flags(0x0020_0000)
            .open(path)
    };
    #[cfg(not(windows))]
    let current = open_regular_identity_file(path);
    let current = match current {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    validate_regular_identity_file(&current)?;
    if !rollout_handles_same_identity(&current, published)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "compressed rollout was replaced; replacement retained",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
        use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
        use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: current owns the delete-capable handle and disposition has
        // exactly the layout and size required by FileDispositionInfo.
        if unsafe {
            SetFileInformationByHandle(
                current.as_raw_handle() as _,
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)
    }
}

/// Exclusive per-rollout lock held only while an append transaction can mutate the plain file.
pub(crate) struct RolloutWriteLock {
    _file: File,
}

/// Acquires the append lock and materializes the canonical plain rollout while
/// compression is excluded. The append guard owns the open handle's residency;
/// the byte guard covers materialization and any subsequent tail repair.
pub(crate) fn lock_rollout_for_append_blocking(
    path: &Path,
) -> io::Result<(PathBuf, RolloutAppendLock, RolloutWriteLock)> {
    let plain_path = plain_rollout_path(path);
    let append_lock = lock_rollout_before_append_blocking(&plain_path)?;
    let write_lock = lock_rollout_for_write_blocking(&plain_path)?;
    let plain_path = materialize_rollout_for_append_locked(plain_path.as_path())?;
    Ok((plain_path, append_lock, write_lock))
}

/// Reserve the representation without materializing or repairing source bytes.
pub(crate) fn lock_rollout_before_append_blocking(path: &Path) -> io::Result<RolloutAppendLock> {
    let lock_file = open_rollout_lock_file(plain_rollout_path(path).as_path())?;
    lock_file.lock_shared()?;
    Ok(RolloutAppendLock { _file: lock_file })
}

pub(crate) fn lock_rollout_for_write_blocking(path: &Path) -> io::Result<RolloutWriteLock> {
    let lock_file = open_rollout_write_lock_file(plain_rollout_path(path).as_path())?;
    lock_file.lock()?;
    Ok(RolloutWriteLock { _file: lock_file })
}


fn try_lock_rollout_for_compression(path: &Path) -> io::Result<Option<File>> {
    let lock_file = open_rollout_lock_file(plain_rollout_path(path).as_path())?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Exclude append handles and compression before discovering representations.
/// Maintenance is nonblocking to avoid waiting on a live writer it must stop first.
pub fn try_lock_rollout_for_maintenance(path: &Path) -> io::Result<File> {
    try_lock_rollout_for_compression(path)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "rollout has a live writer or compressor",
        )
    })
}

/// Opens the existing representation and byte-write lease names without
/// taking either lock. SQLite callers prepare these outside the transaction.
pub(crate) fn prepare_rollout_source_fence(path: &Path) -> io::Result<(File, File)> {
    Ok((open_rollout_lock_file(path)?, open_rollout_write_lock_file(path)?))
}

fn open_rollout_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file(rollout_lock_path(path).as_path())
}

fn open_rollout_write_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file(rollout_write_lock_path(path).as_path())
}

fn open_lock_file(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);

    #[cfg(windows)]
    for _ in 0..3 {
        match options.open(lock_path) {
            // An orphan-lock cleanup briefly holds a no-sharing delete handle.
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 303)) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
    options.open(lock_path)
}

#[cfg(windows)]
fn cleanup_orphan_rollout_lock(lock_path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let Some(name) = lock_path.file_name().and_then(OsStr::to_str) else {
        return Ok(false);
    };
    let Some(plain_name) = name
        .strip_prefix('.')
        .and_then(|name| {
            name.strip_suffix(".write.lock")
                .or_else(|| name.strip_suffix(".lock"))
        })
        .filter(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
    else {
        return Ok(false);
    };
    let plain_path = lock_path.with_file_name(plain_name);
    if plain_path.exists() || path::compressed_rollout_path(&plain_path).exists() {
        return Ok(false);
    }
    let metadata = std::fs::symlink_metadata(lock_path)?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Ok(false);
    }
    // Windows denies this open while *any* read/write handle exists, even
    // one waiting for an OS lock. Delete-on-close excludes new opens until the
    // name is removed. Never unlink POSIX lock inodes: waiters may still own them.
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    match std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(lock_path)
    {
        Ok(file) => {
            drop(file);
            Ok(true)
        }
        Err(error) if matches!(error.raw_os_error(), Some(2 | 5 | 32 | 303)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn rollout_lock_path(path: &Path) -> PathBuf {
    let plain_path = plain_rollout_path(path);
    let file_name = plain_path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    plain_path.with_file_name(format!(".{}.lock", file_name.to_string_lossy()))
}

fn rollout_write_lock_path(path: &Path) -> PathBuf {
    let plain_path = plain_rollout_path(path);
    let file_name = plain_path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    plain_path.with_file_name(format!(".{}.write.lock", file_name.to_string_lossy()))
}

pub(crate) fn materialize_rollout_for_append_locked(path: &Path) -> io::Result<PathBuf> {
    let plain_path = plain_rollout_path(path);
    let compressed_path = path::compressed_rollout_path(&plain_path);
    if plain_path.try_exists()? {
        reconcile_append_representations(&plain_path, &compressed_path)?;
        metrics::materialize("plain_exists");
        return Ok(plain_path);
    }
    if !compressed_path.try_exists()? {
        metrics::materialize("missing");
        return Ok(plain_path);
    }

    let temp_path = temp_path_for(plain_path.as_path(), "decompress");
    if let Some(parent) = plain_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let result: io::Result<()> = (|| {
        let compressed_metadata = std::fs::metadata(compressed_path.as_path())?;
        let modified = compressed_metadata.modified()?;
        let permissions = compressed_metadata.permissions();
        {
            let input = File::open(compressed_path.as_path())?;
            let mut decoder = zstd::stream::read::Decoder::new(input)?;
            let mut output = create_file_with_permissions(temp_path.as_path(), &permissions)?;
            io::copy(&mut decoder, &mut output)?;
            output.flush()?;
            output.set_times(FileTimes::new().set_modified(modified))?;
            output.sync_all()?;
        }
        let published_plain = match std::fs::hard_link(&temp_path, &plain_path) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
            Err(_) => persist_temp_file_noclobber(&temp_path, &plain_path)?,
        };
        let _ = std::fs::remove_file(&temp_path);
        if published_plain {
            remove_compressed_append_source(&compressed_path)
        } else {
            reconcile_append_representations(&plain_path, &compressed_path)
        }
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(temp_path.as_path());
        if err.kind() == io::ErrorKind::NotFound && plain_path.exists() {
            reconcile_append_representations(&plain_path, &compressed_path)?;
            metrics::materialize("materialized_concurrently");
            return Ok(plain_path);
        }
        metrics::materialize("failed");
        tracing::warn!(path = %plain_path.display(), error = %err, "rollout materialization failed");
        return Err(err);
    }
    metrics::materialize("decompressed");
    Ok(plain_path)
}

// The append owner already holds the representation and byte-write locks.
// An interrupted cleanup can leave an identical pair. Never make an
// ambiguous pair diverge, and never discard bytes from a conflicting pair.
fn reconcile_append_representations(plain: &Path, compressed: &Path) -> io::Result<()> {
    let compressed_file = match codex_file_system::open_regular_file_for_read(compressed) {
        Ok((file, _)) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let (plain_file, _) = codex_file_system::open_regular_file_for_read(plain)?;
    let mut plain_reader = io::BufReader::new(plain_file);
    let mut decoder = io::BufReader::new(zstd::stream::read::Decoder::new(compressed_file)?);
    loop {
        let left = io::BufRead::fill_buf(&mut plain_reader)?;
        let right = io::BufRead::fill_buf(&mut decoder)?;
        let count = left.len().min(right.len());
        if left[..count] != right[..count] || (left.is_empty() != right.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "conflicting rollout representations; both copies retained",
            ));
        }
        if count == 0 {
            break;
        }
        io::BufRead::consume(&mut plain_reader, count);
        io::BufRead::consume(&mut decoder, count);
    }
    drop(decoder);
    remove_compressed_append_source(compressed)
}

fn remove_compressed_append_source(compressed: &Path) -> io::Result<()> {
    match std::fs::remove_file(compressed) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn persist_temp_file_noclobber(temp_path: &Path, destination: &Path) -> io::Result<bool> {
    let temp_path = tempfile::TempPath::try_from_path(temp_path)?;
    match temp_path.persist_noclobber(destination) {
        Ok(()) => Ok(true),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.error),
    }
}

/// Returns the plain `.jsonl` path for a plain or compressed rollout path.
pub fn plain_rollout_path(path: &Path) -> PathBuf {
    path::plain_rollout_path(path)
}

/// Parses a rollout file name, returning its plain `.jsonl` name when valid.
pub(crate) fn parse_rollout_file_name(name: &str) -> Option<&str> {
    file_name::parse_rollout_file_name(name)
}

/// A discovered rollout file, represented by exactly one physical path.
///
/// This keeps directory walkers from reimplementing the plain/compressed
/// precedence rules. The physical path may point at either `.jsonl` or
/// `.jsonl.zst`, while `plain_file_name` is always the canonical `.jsonl`
/// filename used for timestamp and id parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolloutFile {
    path: PathBuf,
    plain_file_name: String,
}

impl RolloutFile {
    /// Creates a logical rollout file from a physical path found during discovery.
    ///
    /// Returns `None` for non-rollout names and for compressed siblings hidden by
    /// an existing plain `.jsonl` file, without blocking the executor.
    pub(crate) async fn from_path_async(path: PathBuf) -> Option<Self> {
        let file_name = path.file_name().and_then(OsStr::to_str)?;
        let plain_file_name = file_name::parse_rollout_file_name(file_name)?.to_string();
        if path::is_compressed_rollout_path(&path)
            && tokio::fs::try_exists(plain_rollout_path(&path))
                .await
                .unwrap_or(false)
        {
            return None;
        }
        Some(Self {
            path,
            plain_file_name,
        })
    }

    /// Returns the physical path that should be opened for reads.
    pub(crate) fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// Returns the canonical `.jsonl` filename for timestamp and id parsing.
    pub(crate) fn plain_file_name(&self) -> &str {
        self.plain_file_name.as_str()
    }

    /// Returns whether the physical path is the compressed representation.
    pub(crate) fn is_compressed(&self) -> bool {
        path::is_compressed_rollout_path(self.path.as_path())
    }

    /// Consumes the entry and returns the physical path that should be read.
    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RolloutWireRow {
    Legacy,
    Typed,
    DetachedMarker,
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RolloutWireField {
    FormatVersion,
    #[serde(rename = "type")]
    Kind,
    #[serde(other)]
    Ignore,
}

#[derive(Default)]
struct RolloutWireHeader {
    version: Option<serde_json::Value>,
    kind: Option<serde_json::Value>,
    saw_non_legacy_version: bool,
    duplicate: bool,
}

impl<'de> serde::de::Visitor<'de> for &mut RolloutWireHeader {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a rollout record object")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(field) = map.next_key()? {
            match field {
                RolloutWireField::FormatVersion => {
                    let value: serde_json::Value = map.next_value()?;
                    self.saw_non_legacy_version |= value.as_u64().is_none_or(|version| {
                        version != 0 && version != u64::from(CURRENT_ROLLOUT_FORMAT_VERSION)
                    });
                    self.duplicate |= self.version.replace(value).is_some();
                }
                RolloutWireField::Kind => {
                    self.duplicate |= self.kind.replace(map.next_value()?).is_some();
                }
                RolloutWireField::Ignore => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

/// Tracks the wire format before a caller can skip or hydrate a physical row.
#[derive(Default)]
pub(crate) struct RolloutWireFormat {
    records: usize,
    typed: bool,
}

impl RolloutWireFormat {
    pub(crate) fn advance_record(&mut self) {
        self.records = self.records.saturating_add(1);
    }

    /// A full-history decoder consumes every typed row, so the bounded
    /// writer prefix only dispatches to that decoder; it cannot certify a row.
    pub(crate) fn observe_history_line(&mut self, line: &str) -> io::Result<RolloutWireRow> {
        if self.typed && RolloutLine::is_typed_json_prefix(line) {
            self.advance_record();
            Ok(RolloutWireRow::Typed)
        } else {
            self.observe_line(line)
        }
    }

    /// Identifies the row before a detached body is read. Canonical legacy
    /// envelopes stay on the prefix-only path, including detached references.
    pub(crate) fn observe_line(&mut self, line: &str) -> io::Result<RolloutWireRow> {
        self.advance_record();
        if crate::metadata::rollout_record_tag(line.as_bytes()).is_some() {
            return Ok(RolloutWireRow::Legacy);
        }

        if line.trim().is_empty() {
            return Ok(RolloutWireRow::Legacy);
        }
        let mut header = RolloutWireHeader::default();
        let mut parser = serde_json::Deserializer::from_str(line);
        let parsed = serde::Deserializer::deserialize_map(&mut parser, &mut header)
            .and_then(|()| parser.end());
        if let Err(error) = parsed {
            // A torn legacy row remains a recoverable gap. If the parser
            // already encountered a new version, never discard its frame.
            if self.typed || header.saw_non_legacy_version {
                return Err(self.invalid_record(error));
            }
            return Ok(RolloutWireRow::Legacy);
        }
        if header.saw_non_legacy_version && header.duplicate {
            return Err(self.invalid_record("ambiguous format_version or record type"));
        }
        let Some(version) = header.version else {
            return Ok(RolloutWireRow::Legacy);
        };
        let kind = header.kind.as_ref().and_then(serde_json::Value::as_str);
        match version.as_u64() {
            Some(0) => Ok(RolloutWireRow::Legacy),
            Some(version) if version == u64::from(CURRENT_ROLLOUT_FORMAT_VERSION) => {
                Ok(RolloutWireRow::Legacy)
            }
            Some(version) if version == u64::from(TYPED_ROLLOUT_FORMAT_VERSION) => {
                let row = if kind == Some(crate::payload_artifact::KIND) {
                    let reference: serde_json::Value = serde_json::from_str(line)
                        .map_err(|error| self.invalid_record(error))?;
                    if !crate::payload_artifact::may_be_reference(line)
                        || !crate::payload_artifact::is_detached_session_meta_marker(&reference)
                    {
                        return Err(self.invalid_record(
                            "version 2 permits only a session_meta reference as a detached marker",
                        ));
                    }
                    RolloutWireRow::DetachedMarker
                } else {
                    RolloutWireRow::Typed
                };
                let is_marker = row == RolloutWireRow::DetachedMarker
                    || kind == Some("session_meta");
                if self.records == 1 && is_marker {
                    self.typed = true;
                } else if !self.typed || is_marker {
                    return Err(self.invalid_record(
                        "version 2 requires exactly one version-2 session_meta marker as the first row",
                    ));
                }
                Ok(row)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported rollout format version {version} at record {}", self.records),
            )),
        }
    }

    pub(crate) fn invalid_record(&self, cause: impl std::fmt::Display) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rollout record {}: {cause}", self.records),
        )
    }
}

/// Line-oriented rollout reader returned by [`open_rollout_line_reader`].
pub struct RolloutLineReader {
    inner: RolloutLineReaderInner,
    path: PathBuf,
    last_line_terminated: bool,
    last_line_typed: bool,
    wire_format: RolloutWireFormat,
    source_revision: Option<crate::diagnostic_revision::Revision>,
    source_only: bool,
    exclude_context_replay: bool,
    enroll_payloads: bool,
    unresolved_payloads: usize,
    payload_versions: Option<
        std::collections::BTreeMap<PathBuf, crate::payload_artifact::PayloadDependencyVersion>,
    >,
}

enum RolloutLineReaderInner {
    Plain {
        reader: tokio::io::BufReader<tokio::fs::File>,
        partial: Vec<u8>,
    },
    Blocking(BlockingRolloutLineReader),
}

type RawRecord = (Vec<u8>, bool);

struct BlockingRolloutLineReader {
    // The decoder only has to be Send. Exclusive get_mut access avoids locking
    // and preserves the public rollout reader's existing Sync auto-trait.
    state: std::sync::Mutex<Option<BlockingReaderState>>,
    pending: Option<tokio::task::JoinHandle<BlockingReaderState>>,
}

struct BlockingReaderState {
    reader: io::BufReader<Box<dyn io::Read + Send>>,
    partial: Vec<u8>,
    ready: VecDeque<(String, bool)>,
    eof: bool,
    error: Option<io::Error>,
}

impl BlockingReaderState {
    fn read_step(mut self) -> Self {
        use std::io::BufRead;

        let mut budget = RAW_READER_STEP_BYTES;
        // Historical inline records have no format-level size limit. Only one
        // unfinished record can grow across steps; don't prefetch behind it.
        while budget != 0 && self.ready.len() < COMPRESSED_READER_BATCH_RECORDS {
            let buf = match self.reader.fill_buf() {
                Ok([]) => {
                    self.eof = true;
                    if !self.partial.is_empty() {
                        let tail = decode_rollout_line(std::mem::take(&mut self.partial));
                        self.ready.push_back((tail, false));
                    }
                    break;
                }
                Ok(buf) => &buf[..buf.len().min(budget)],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.partial = Vec::new();
                    self.error = Some(error);
                    self.eof = true;
                    break;
                }
            };
            let newline = buf.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(buf.len(), |index| index + 1);
            self.partial.extend_from_slice(&buf[..count]);
            self.reader.consume(count);
            budget -= count;
            if newline.is_some() {
                let line = std::mem::take(&mut self.partial);
                let oversized = line.len() >= RAW_READER_STEP_BYTES;
                self.ready.push_back((decode_rollout_line(line), true));
                if oversized {
                    break;
                }
            }
        }
        self
    }
}

impl BlockingRolloutLineReader {
    async fn next_line(&mut self) -> io::Result<Option<(String, bool)>> {
        loop {
            let cached = self
                .state
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = cached.as_mut() {
                if let Some(record) = state.ready.pop_front() {
                    return Ok(Some(record));
                }
                if let Some(error) = state.error.take() {
                    return Err(error);
                }
                if state.eof {
                    return Ok(None);
                }
            }
            if self.pending.is_none() {
                let Some(state) = cached.take() else {
                    return Ok(None);
                };
                // Never keep a worker waiting for the consumer: the consumer
                // may need that same blocking pool to hydrate this batch.
                self.pending = Some(tokio::task::spawn_blocking(move || state.read_step()));
            }
            // Keep the join handle in the reader when the caller cancels this
            // particular read, so a later read can still collect the same bytes.
            let state = self.pending.as_mut().expect("rollout read is pending").await;
            self.pending = None;
            *cached = Some(state.map_err(io::Error::other)?);
        }
    }
}

impl Drop for BlockingRolloutLineReader {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            // A queued step need not run; an active step finishes its byte slice.
            pending.abort();
        }
    }
}

async fn next_plain_raw_record(
    reader: &mut tokio::io::BufReader<tokio::fs::File>,
    partial: &mut Vec<u8>,
) -> io::Result<Option<RawRecord>> {
    let mut budget = RAW_READER_STEP_BYTES;
    loop {
        let buf = match reader.fill_buf().await {
            Ok(buf) => buf,
            Err(error) => {
                *partial = Vec::new();
                return Err(error);
            }
        };
        if buf.is_empty() {
            return Ok((!partial.is_empty()).then(|| (std::mem::take(partial), false)));
        }
        let buf = &buf[..buf.len().min(budget)];
        let newline = buf.iter().position(|&byte| byte == b'\n');
        let count = newline.map_or(buf.len(), |index| index + 1);
        partial.extend_from_slice(&buf[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some((std::mem::take(partial), true)));
        }
        budget -= count;
        if budget == 0 {
            tokio::task::yield_now().await;
            budget = RAW_READER_STEP_BYTES;
        }
    }
}

impl RolloutLineReader {
    pub(crate) fn exclude_context_replay(&mut self) {
        self.exclude_context_replay = true;
    }

    pub(crate) fn capture_source_revision(&mut self, source_only: bool) {
        self.source_revision = Some(Default::default());
        self.source_only = source_only;
    }
    pub(crate) fn source_revision(&self) -> Option<serde_json::Value> {
        self.source_revision.as_ref().map(crate::diagnostic_revision::Revision::value)
    }
    pub(crate) fn capture_payload_versions(&mut self) {
        self.payload_versions = Some(Default::default());
    }

    pub(crate) fn take_payload_versions(
        &mut self,
    ) -> Vec<crate::payload_artifact::PayloadDependencyVersion> {
        self.payload_versions
            .take()
            .unwrap_or_default()
            .into_values()
            .collect()
    }

    pub(crate) fn enroll_payload_dependencies(&mut self) {
        self.enroll_payloads = true;
    }
    pub(crate) fn last_line_terminated(&self) -> bool {
        self.last_line_terminated
    }

    pub(crate) fn unresolved_payloads(&self) -> usize {
        self.unresolved_payloads
    }

    /// Reads the next JSONL record from the rollout.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        match self.next_record_inner(false, None, /*full_history*/ false).await? {
            Some(HydratedRecord::Text(line)) => {
                if self.last_line_typed {
                    RolloutLine::try_decode_typed_json(&line)
                        .unwrap_or_else(|| serde_json::from_str(&line))
                        .map_err(|error| self.wire_format.invalid_record(error))?;
                }
                Ok(Some(line))
            }
            None => Ok(None),
            Some(HydratedRecord::Parsed(_)) => unreachable!("text-only rollout reader"),
        }
    }

    pub(crate) async fn next_record(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
    ) -> io::Result<Option<HydratedRecord>> {
        self.next_record_inner(decode_value, timing, /*full_history*/ true)
            .await
    }

    async fn next_record_inner(
        &mut self,
        decode_value: bool,
        timing: Option<&mut crate::payload_artifact::AppendPayloadTiming>,
        full_history: bool,
    ) -> io::Result<Option<HydratedRecord>> {
        let line = match &mut self.inner {
            RolloutLineReaderInner::Plain { reader, partial } => next_plain_raw_record(reader, partial)
                .await
                .map(|line| line.map(|(line, terminated)| (decode_rollout_line(line), terminated))),
            RolloutLineReaderInner::Blocking(reader) => reader.next_line().await,
        }?;
        let Some((line, terminated)) = line else {
            return Ok(None);
        };
        self.last_line_terminated = terminated;
        if let Some(revision) = self.source_revision.as_mut() { revision.push(&line, terminated); }
        if self.source_only {
            self.last_line_typed = false;
            return Ok(Some(HydratedRecord::Text(line)));
        }
        let row = if full_history {
            self.wire_format.observe_history_line(&line)?
        } else {
            self.wire_format.observe_line(&line)?
        };
        self.last_line_typed = row != RolloutWireRow::Legacy;
        if row == RolloutWireRow::Typed
            || (row == RolloutWireRow::Legacy && !crate::payload_artifact::may_be_reference(&line))
        {
            return Ok(Some(HydratedRecord::Text(line)));
        }
        if self.exclude_context_replay
            && crate::payload_artifact::is_context_replay_reference(&line)
        {
            // Return the small reference for the operational decoder to account
            // for its record slot without opening or retaining the diagnostic blob.
            return Ok(Some(HydratedRecord::Text(line)));
        }
        if self.enroll_payloads && crate::payload_artifact::is_context_replay_reference(&line) {
            // Append preflight never consumes a diagnostic replay body either: the
            // resumed history and append visitors discard it. Confirm the body is
            // present at its recorded size and enroll it for the durable barrier
            // without reading, hashing or parsing it. A missing or wrong-size body
            // stays an unresolved payload; full diagnostic readers still verify it.
            let path = self.path.clone();
            let payload_sync_owner = crate::payload_artifact::PayloadSyncOwner::new(&path);
            let measure = timing.is_some();
            let capture_versions = self.payload_versions.is_some();
            let (line, result, elapsed, dependencies) = tokio::task::spawn_blocking(move || {
                let started = measure.then(std::time::Instant::now);
                let dependencies = capture_versions
                    .then(|| crate::payload_artifact::named_payload_version(&path, &line))
                    .unwrap_or_default();
                let result = crate::payload_artifact::enroll_replay_reference(&path, &line);
                drop(payload_sync_owner);
                (line, result, started.map(|started| started.elapsed()), dependencies)
            })
            .await
            .map_err(io::Error::other)?;
            if let Some(versions) = &mut self.payload_versions {
                for dependency in dependencies {
                    versions.entry(dependency.path.clone()).or_insert(dependency);
                }
            }
            if let Some(timing) = timing {
                timing.candidates += 1;
                timing.replay_size_checked += 1;
                if let Some(elapsed) = elapsed {
                    timing.enroll += elapsed;
                }
            }
            return match result {
                Ok(()) => Ok(Some(HydratedRecord::Text(line))),
                Err(error) => {
                    self.unresolved_payloads = self.unresolved_payloads.saturating_add(1);
                    tracing::warn!(path = %self.path.display(), %error, "skipping unreadable rollout payload");
                    Ok(Some(HydratedRecord::Text("invalid rollout payload record".to_owned())))
                }
            };
        }
        let path = self.path.clone();
        let enroll = self.enroll_payloads;
        let capture_versions = self.payload_versions.is_some();
        let payload_sync_owner = enroll.then(|| crate::payload_artifact::PayloadSyncOwner::new(&path));
        let measure_payload = timing.is_some();
        let (version, result, contribution) = tokio::task::spawn_blocking(move || {
            let version = capture_versions
                .then(|| crate::payload_artifact::named_payload_version(&path, &line))
                .unwrap_or_default();
            let mut contribution = measure_payload.then(Default::default);
            let result = crate::payload_artifact::hydrate_record(
                &path,
                line,
                enroll,
                decode_value,
                contribution.as_mut(),
            );
            drop(payload_sync_owner);
            (version, result, contribution)
        })
        .await
        .map_err(io::Error::other)?;
        if let (Some(timing), Some(contribution)) = (timing, contribution) {
            timing.add(contribution);
        }
        if let Some(versions) = &mut self.payload_versions {
            for version in version {
                // Retain the first pre-hydration observation for repeated references:
                // replacement during replay must invalidate this projection.
                versions.entry(version.path.clone()).or_insert(version);
            }
        }
        match result {
            Ok(line) => Ok(Some(line)),
            Err(error) if row == RolloutWireRow::DetachedMarker => {
                Err(self.wire_format.invalid_record(error))
            }
            Err(error) => {
                self.unresolved_payloads = self.unresolved_payloads.saturating_add(1);
                tracing::warn!(path = %self.path.display(), %error, "skipping unreadable rollout payload");
                // Keep the record slot, like torn UTF-8/JSON: consumers continue
                // and the recorder counts the malformed record.
                Ok(Some(HydratedRecord::Text("invalid rollout payload record".to_owned())))
            }
        }
    }
}

/// Converts one raw JSONL record, without its line ending, into text.
///
/// Records are written as complete UTF-8 lines, but a process killed mid-append can
/// tear the last one inside a multi-byte character, and the next append then
/// terminates that fragment in place. Emit a non-JSON record for invalid UTF-8 so
/// callers count and skip it without losing later records. Lossy decoding could
/// instead turn corrupted bytes inside a JSON string into apparently valid evidence.
pub(crate) fn decode_rollout_line(mut line: Vec<u8>) -> String {
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    String::from_utf8(line).unwrap_or_else(|_| "invalid UTF-8 rollout record".to_owned())
}

/// Blocking counterpart of [`existing_rollout_path`] for scans already off the executor.
pub(crate) fn existing_rollout_path_blocking(path: &Path) -> Option<PathBuf> {
    path::try_existing_rollout_path_blocking(path).ok().flatten()
}

/// Blocking open with the same bounded representation-transition retry as
/// [`open_rollout_line_reader`].
pub(crate) fn open_rollout_file_with_retry(path: &Path) -> io::Result<(PathBuf, File)> {
    open_rollout_file_with(path, |physical| File::open(physical))
}

fn open_rollout_file_with(
    path: &Path,
    open: impl Fn(&Path) -> io::Result<File>,
) -> io::Result<(PathBuf, File)> {
    let open_once = || {
        let physical = path::try_existing_rollout_path_blocking(path)?
            .unwrap_or_else(|| path.to_path_buf());
        open(&physical).map(|file| (physical, file))
    };
    for _ in 0..MAX_OPEN_RETRIES {
        match open_once() {
            Ok(opened) => return Ok(opened),
            Err(error) if is_retryable_open_error(&error) => {
                std::thread::sleep(OPEN_ROLLOUT_LINE_READER_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
    open_once()
}

/// Hydrates a selected rollout for feedback on a blocking thread. Both raw
/// records and referenced bodies are bounded before allocation. On any gap the
/// caller omits this attachment with the record-specific error, never silently
/// uploads a smaller stub-only history. Version-2 rows are projected to v1;
/// the source and sidecars are read-only.
pub fn read_rollout_for_feedback(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::BufRead;
    use std::io::Read;

    let (physical, file) = open_rollout_file_with(path, |physical| {
        codex_file_system::open_regular_file_for_read(physical).map(|(file, _)| file)
    })?;
    let input: Box<dyn Read> = if path::is_compressed_rollout_path(&physical) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let mut reader = io::BufReader::new(input);
    let mut output = Vec::new();
    let mut record = 0_u64;
    let mut wire_format = RolloutWireFormat::default();
    loop {
        let remaining = max_bytes.saturating_sub(output.len());
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take(remaining as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(output);
        }
        record = record.saturating_add(1);
        if read > remaining {
            return Err(io::Error::other(format!(
                "rollout record {record} exceeds the remaining {remaining}-byte export budget"
            )));
        }
        let line = String::from_utf8(line)
            .map_err(|_| io::Error::other(format!("rollout record {record} has invalid UTF-8")))?;
        let row = wire_format.observe_line(&line)?;
        let line = if row == RolloutWireRow::Typed {
            line
        } else {
            crate::payload_artifact::hydrate_line_bounded(&physical, line, remaining as u64)
                .map_err(|error| io::Error::other(format!("rollout record {record}: {error}")))?
        };
        let line = if row == RolloutWireRow::Legacy {
            line
        } else {
            let value = serde_json::from_str(&line)
                .map_err(|error| wire_format.invalid_record(error))?;
            let value = normalize_rollout_v2(value)
                .map_err(|error| wire_format.invalid_record(error))?;
            serde_json::to_string(&value).map_err(io::Error::other)?
        };
        let needs_newline = !line.ends_with('\n');
        if line.len().saturating_add(usize::from(needs_newline)) > remaining {
            return Err(io::Error::other(format!(
                "hydrated rollout record {record} exceeds the remaining {remaining}-byte export budget"
            )));
        }
        output.extend_from_slice(line.as_bytes());
        if needs_newline {
            output.push(b'\n');
        }
    }
}

mod worker {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::fs::FileTimes;
    use std::fs::Permissions;
    use std::io;
    use std::io::Write;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::SystemTime;

    use tracing::debug;
    use tracing::info;
    use tracing::warn;

    use tokio::task::JoinSet;

    use crate::ARCHIVED_SESSIONS_SUBDIR;
    use crate::SESSIONS_SUBDIR;

    use super::metrics;
    use super::path;
    use super::try_lock_rollout_for_compression;

    const TEMP_SUFFIX: &str = ".tmp";
    const COMPRESSION_LEVEL: i32 = 3;
    const MIN_ROLLOUT_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const RUN_MARKER_STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
    const TEMP_FILE_STALE_AFTER: Duration = RUN_MARKER_STALE_AFTER;
    // Stop scheduling at this deadline, then drain in-flight compression jobs.
    const WORKER_MAX_RUNTIME: Duration = Duration::from_secs(5 * 60 * 60);
    const RUN_MARKER_FILE_NAME: &str = "rollout-compression.lock";
    const MAX_CONCURRENT_COMPRESSION_JOBS: usize = 2;

    #[derive(Default)]
    struct CompressionStats {
        scanned: usize,
        compressed: usize,
        skipped: usize,
        failed: usize,
    }

    // Keep the inode stable: ownership is the OS lock, and nonempty contents
    // record the cooldown after a completed run.
    pub(super) struct CompressionRunMarker {
        file: File,
        clear_on_drop: bool,
    }

    impl CompressionRunMarker {
        pub(super) fn try_claim(codex_home: &Path) -> io::Result<Option<Self>> {
            let marker_dir = codex_home.join(".tmp");
            std::fs::create_dir_all(&marker_dir)?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(marker_dir.join(RUN_MARKER_FILE_NAME))?;
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(err) => return Err(err.into()),
            }
            let metadata = file.metadata()?;
            let stale = metadata
                .modified()
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age >= RUN_MARKER_STALE_AFTER);
            if metadata.len() > 0 && !stale {
                return Ok(None);
            }
            let mut marker = Self { file, clear_on_drop: true };
            marker.file.set_len(0)?;
            writeln!(
                marker.file,
                "pid={} started_at={:?}",
                std::process::id(),
                SystemTime::now()
            )?;
            Ok(Some(marker))
        }

        pub(super) fn persist(mut self) {
            self.clear_on_drop = false;
        }
    }

    impl Drop for CompressionRunMarker {
        fn drop(&mut self) {
            if self.clear_on_drop {
                let _ = self.file.set_len(0);
            }
        }
    }

    pub(super) fn spawn(
        handle: &tokio::runtime::Handle,
        codex_home: PathBuf,
        stopped: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        handle.spawn(run_periodically_until(
            codex_home,
            RUN_MARKER_STALE_AFTER,
            stopped,
        ))
    }


    async fn run_periodically_until(
        codex_home: PathBuf,
        interval: Duration,
        mut stopped: tokio::sync::watch::Receiver<bool>,
    ) {
        loop {
            if *stopped.borrow() {
                break;
            }
            if let Err(err) = run(codex_home.clone(), &stopped).await {
                warn!(
                    "rollout compression worker failed for {}: {err}",
                    codex_home.display()
                );
            }
            if *stopped.borrow() {
                break;
            }
            tokio::select! {
                _ = stopped.changed() => break,
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    async fn run(
        codex_home: PathBuf,
        stopped: &tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<()> {
        let marker_home = codex_home.clone();
        let marker = match tokio::task::spawn_blocking(move || {
            CompressionRunMarker::try_claim(marker_home.as_path())
        })
        .await
        .map_err(io::Error::other)?
        {
            Ok(Some(marker)) => marker,
            Ok(None) => {
                metrics::run("skipped_already_running");
                debug!(
                    "rollout compression worker recently ran or is already running for {}",
                    codex_home.display()
                );
                return Ok(());
            }
            Err(err) => {
                metrics::run("failed");
                return Err(err);
            }
        };

        metrics::run("started");
        let window = SchedulingWindow {
            started_at: Instant::now(),
            stopped,
        };
        let result = async {
            let mut stats = CompressionStats::default();
            for root in [
                codex_home.join(ARCHIVED_SESSIONS_SUBDIR),
                codex_home.join(SESSIONS_SUBDIR),
            ] {
                if !window.is_open() {
                    break;
                }
                compress_rollouts_in_root(root.as_path(), &window, &mut stats).await?;
            }
            Ok::<_, io::Error>(stats)
        }
        .await;
        // Keep the marker through reclamation. A skipped compression pass
        // must not start a second process-wide inventory of payload objects.
        let should_reclaim = !*stopped.borrow();
        if should_reclaim
            && let Err(error) = crate::payload_artifact::reclaim_payload_artifacts(&codex_home).await
        {
            warn!(%error, "rollout payload stage reclamation failed");
        }
        let stats = match result {
            Ok(stats) => stats,
            Err(err) => {
                metrics::run("failed");
                metrics::run_duration("failed", window.started_at.elapsed());
                tokio::task::spawn_blocking(move || drop(marker))
                    .await
                    .map_err(io::Error::other)?;
                return Err(err);
            }
        };
        info!(
            "rollout compression worker finished: scanned={}, compressed={}, skipped={}, failed={}",
            stats.scanned, stats.compressed, stats.skipped, stats.failed
        );
        if *stopped.borrow() {
            metrics::run("stopped");
            metrics::run_duration("stopped", window.started_at.elapsed());
            // An interrupted pass must not impose the completed-pass cooldown.
            tokio::task::spawn_blocking(move || drop(marker))
                .await
                .map_err(io::Error::other)?;
        } else {
            metrics::run("completed");
            metrics::run_duration("completed", window.started_at.elapsed());
            marker.persist();
        }
        Ok(())
    }

    struct SchedulingWindow<'a> {
        started_at: Instant,
        stopped: &'a tokio::sync::watch::Receiver<bool>,
    }

    impl SchedulingWindow<'_> {
        fn is_open(&self) -> bool {
            !*self.stopped.borrow() && self.started_at.elapsed() < WORKER_MAX_RUNTIME
        }

        fn admit<T>(&self, schedule: impl FnOnce() -> T) -> Option<T> {
            // Keep the read guard through the synchronous submission: it
            // cannot pass a stop publication by the last owner.
            let stopped = self.stopped.borrow();
            if *stopped || self.started_at.elapsed() >= WORKER_MAX_RUNTIME {
                return None;
            }
            Some(schedule())
        }
    }

    async fn compress_rollouts_in_root(
        root: &Path,
        window: &SchedulingWindow<'_>,
        stats: &mut CompressionStats,
    ) -> io::Result<()> {
        if !window.is_open() || !tokio::fs::try_exists(root).await? {
            return Ok(());
        }
        let mut stack = vec![root.to_path_buf()];
        let mut jobs = JoinSet::new();
        'walk: while let Some(dir) = stack.pop() {
            if !window.is_open() {
                break;
            }
            let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
                Ok(read_dir) => read_dir,
                Err(err) => {
                    warn!(
                        "failed to read rollout compression directory {}: {err}",
                        dir.display()
                    );
                    continue;
                }
            };
            loop {
                if !window.is_open() {
                    break 'walk;
                }
                let entry = match read_dir.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(err) => {
                        drain_compression_jobs(&mut jobs, stats).await;
                        return Err(err);
                    }
                };
                if !window.is_open() {
                    break 'walk;
                }
                let path = entry.path();
                let file_type = match entry.file_type().await {
                    Ok(file_type) => file_type,
                    Err(err) => {
                        warn!(
                            "failed to read rollout compression file type {}: {err}",
                            path.display()
                        );
                        continue;
                    }
                };
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                // Metadata may have completed after the scheduling cutoff.
                // Do not start housekeeping then; already owned jobs still drain.
                if !window.is_open() {
                    break 'walk;
                }
                cleanup_stale_temp(&entry, window).await;
                if !window.is_open() {
                    break 'walk;
                }
                #[cfg(windows)]
                if path
                    .extension()
                    .is_some_and(|extension| extension == "lock")
                {
                    let lock_path = path.clone();
                    let Some(task) = window.admit(|| {
                        tokio::task::spawn_blocking(move || {
                            super::cleanup_orphan_rollout_lock(&lock_path)
                        })
                    }) else {
                        break 'walk;
                    };
                    match task.await {
                        Ok(Ok(_)) => {}
                        result => debug!(?result, "orphan rollout lock cleanup skipped"),
                    }
                }
                // Only plain rollout files are eligible. Do not probe the
                // plain sibling of a compressed entry we would discard anyway.
                if path::is_compressed_rollout_path(&path)
                    || path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .and_then(super::parse_rollout_file_name)
                        .is_none()
                {
                    continue;
                }
                stats.scanned = stats.scanned.saturating_add(1);
                metrics::file("scanned");
                while jobs.len() >= MAX_CONCURRENT_COMPRESSION_JOBS {
                    collect_next_compression_job(&mut jobs, stats).await;
                }
                let scheduled = window.admit(|| {
                    jobs.spawn_blocking(move || {
                        let started_at = Instant::now();
                        let result = compress_rollout_if_cold_blocking(path.as_path());
                        let duration = started_at.elapsed();
                        (path, duration, result)
                    })
                });
                if scheduled.is_none() {
                    break 'walk;
                }
            }
        }
        drain_compression_jobs(&mut jobs, stats).await;
        Ok(())
    }

    type CompressionJobResult = (PathBuf, Duration, io::Result<CompressionMeasurement>);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CompressionOutcome {
        Compressed,
        SkippedNotCold,
        SkippedChanged,
        SkippedAlreadyCompressed,
        SkippedLocked,
    }

    impl CompressionOutcome {
        fn tag(self) -> &'static str {
            match self {
                CompressionOutcome::Compressed => "compressed",
                CompressionOutcome::SkippedNotCold => "skipped_not_cold",
                CompressionOutcome::SkippedChanged => "skipped_changed",
                CompressionOutcome::SkippedAlreadyCompressed => "skipped_already_compressed",
                CompressionOutcome::SkippedLocked => "skipped_locked",
            }
        }
    }

    struct CompressionMeasurement {
        outcome: CompressionOutcome,
        source_bytes: Option<u64>,
        compressed_bytes: Option<u64>,
    }

    impl CompressionMeasurement {
        fn new(
            outcome: CompressionOutcome,
            source_bytes: Option<u64>,
            compressed_bytes: Option<u64>,
        ) -> Self {
            Self {
                outcome,
                source_bytes,
                compressed_bytes,
            }
        }
    }

    enum ColdFileState {
        Cold(FileState),
        NotCold(Option<FileState>),
    }

    async fn drain_compression_jobs(
        jobs: &mut JoinSet<CompressionJobResult>,
        stats: &mut CompressionStats,
    ) {
        while !jobs.is_empty() {
            collect_next_compression_job(jobs, stats).await;
        }
    }

    async fn collect_next_compression_job(
        jobs: &mut JoinSet<CompressionJobResult>,
        stats: &mut CompressionStats,
    ) {
        let Some(result) = jobs.join_next().await else {
            return;
        };
        match result {
            Ok((_, duration, Ok(measurement))) => {
                let outcome = measurement.outcome;
                match outcome {
                    CompressionOutcome::Compressed => {
                        stats.compressed = stats.compressed.saturating_add(1);
                    }
                    CompressionOutcome::SkippedNotCold
                    | CompressionOutcome::SkippedChanged
                    | CompressionOutcome::SkippedAlreadyCompressed
                    | CompressionOutcome::SkippedLocked => {
                        stats.skipped = stats.skipped.saturating_add(1);
                    }
                }
                metrics::file(outcome.tag());
                metrics::file_duration(outcome.tag(), duration);
                if let Some(source_bytes) = measurement.source_bytes {
                    metrics::source_bytes(outcome.tag(), source_bytes);
                }
                if let Some(compressed_bytes) = measurement.compressed_bytes {
                    metrics::compressed_bytes(outcome.tag(), compressed_bytes);
                    if let Some(source_bytes) = measurement.source_bytes {
                        metrics::compression_ratio(outcome.tag(), source_bytes, compressed_bytes);
                    }
                }
            }
            Ok((path, duration, Err(err))) => {
                stats.failed = stats.failed.saturating_add(1);
                metrics::file("failed");
                metrics::file_duration("failed", duration);
                warn!("failed to compress rollout {}: {err}", path.display());
            }
            Err(err) => {
                stats.failed = stats.failed.saturating_add(1);
                metrics::file("failed");
                warn!("rollout compression task failed: {err}");
            }
        }
    }

    fn compress_rollout_if_cold_blocking(path: &Path) -> io::Result<CompressionMeasurement> {
        // A known-hot/missing/non-file candidate needs no physical lock. This
        // observation only skips work; eligible files are rechecked under the
        // lock below, and errors retain the original fenced diagnostic path.
        if let Ok(ColdFileState::NotCold(state)) = cold_file_state(path) {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedNotCold,
                state.map(|state| state.len),
                /*compressed_bytes*/ None,
            ));
        }
        // A home-authoritative sweep must not race a representation rename.
        let payload_dir = crate::payload_artifact::root(path);
        let _collector = if payload_dir.parent().is_some_and(crate::home_retention_enabled) {
            Some(crate::payload_artifact::lock_publication(path)?)
        } else { None };
        let Some(_rollout_lock) = try_lock_rollout_for_compression(path)? else {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedLocked,
                /*source_bytes*/ None,
                /*compressed_bytes*/ None,
            ));
        };
        let before = match cold_file_state(path)? {
            ColdFileState::Cold(state) => state,
            ColdFileState::NotCold(state) => {
                return Ok(CompressionMeasurement::new(
                    CompressionOutcome::SkippedNotCold,
                    state.map(|state| state.len),
                    /*compressed_bytes*/ None,
                ));
            }
        };
        let source_bytes = Some(before.len);
        let compressed_path = path::compressed_rollout_path(path);
        if compressed_path.try_exists()?
            && !rollback_duplicate_compression(path, &compressed_path, &before)?
        {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedAlreadyCompressed,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }

        let temp_dir = compressed_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(temp_dir)?;
        let mut temp_file = tempfile::Builder::new()
            .prefix("rollout-compress-")
            .suffix(TEMP_SUFFIX)
            .tempfile_in(temp_dir)?;
        encode_zstd_to_writer(path, temp_file.as_file_mut())?;
        temp_file.as_file_mut().flush()?;
        verify_zstd(temp_file.path())?;
        if !same_file_state(path, &before)? {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedChanged,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }
        set_file_metadata(temp_file.as_file(), before.modified, &before.permissions)?;
        temp_file.as_file().sync_all()?;
        let compressed_bytes = temp_file.as_file().metadata()?.len();

        let published = match temp_file.persist_noclobber(compressed_path.as_path()) {
            Ok(file) => file,
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(CompressionMeasurement::new(
                    CompressionOutcome::SkippedAlreadyCompressed,
                    source_bytes,
                    /*compressed_bytes*/ None,
                ));
            }
            Err(err) => return Err(err.error),
        };
        if !same_file_state(path, &before)? {
            super::remove_owned_rollout_file(&compressed_path, &published)?;
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedChanged,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }
        if let Err(error) = std::fs::remove_file(path) {
            // Roll back a failed publication rather than leaving an ambiguous pair.
            // For non-NotFound errors only roll back while the plain source remains.
            if (error.kind() == io::ErrorKind::NotFound || same_file_state(path, &before)?)
                && let Err(cleanup) = super::remove_owned_rollout_file(&compressed_path, &published)
            {
                return Err(io::Error::other(format!(
                    "rollout source removal failed: {error}; compressed publication cleanup failed: {cleanup}"
                )));
            }
            return Err(error);
        }
        Ok(CompressionMeasurement::new(
            CompressionOutcome::Compressed,
            source_bytes,
            Some(compressed_bytes),
        ))
    }


    fn rollback_duplicate_compression(
        plain_path: &Path,
        compressed_path: &Path,
        expected: &FileState,
    ) -> io::Result<bool> {
        let compressed = super::open_rollout_duplicate(compressed_path)?;
        let metadata = compressed.metadata()?;
        // Our compressor copies these attributes. A different stamp is not
        // evidence of an interrupted publication; keep both representations.
        if metadata.modified()? != expected.modified || metadata.permissions() != expected.permissions
        {
            return Ok(false);
        }
        let plain = super::open_rollout_duplicate(plain_path)?;
        if !super::rollouts_have_identical_bytes(
            (plain_path, &plain),
            (compressed_path, &compressed),
        )? || !same_file_state(plain_path, expected)?
            || !super::rollout_handles_same_identity(
                &super::open_rollout_duplicate(plain_path)?,
                &plain,
            )?
        {
            return Ok(false);
        }
        let compared = compressed.metadata()?;
        if compared.len() != metadata.len()
            || compared.modified()? != metadata.modified()?
            || compared.permissions() != metadata.permissions()
        {
            return Ok(false);
        }
        // Keep the authoritative plain copy. Drop only the exact redundant
        // object we compared, then let the normal compression transaction retry.
        super::remove_owned_rollout_file(compressed_path, &compressed)?;
        Ok(true)
    }

    struct FileState {
        len: u64,
        modified: SystemTime,
        permissions: Permissions,
    }

    fn cold_file_state(path: &Path) -> io::Result<ColdFileState> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ColdFileState::NotCold(None));
            }
            Err(err) => return Err(err),
        };
        if !metadata.is_file() {
            return Ok(ColdFileState::NotCold(None));
        }
        let modified = metadata.modified()?;
        let state = FileState {
            len: metadata.len(),
            modified,
            permissions: metadata.permissions(),
        };
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        if age < MIN_ROLLOUT_AGE {
            return Ok(ColdFileState::NotCold(Some(state)));
        }
        Ok(ColdFileState::Cold(state))
    }

    fn same_file_state(path: &Path, expected: &FileState) -> io::Result<bool> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(metadata.len() == expected.len
                && metadata.modified()? == expected.modified
                && metadata.permissions() == expected.permissions),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn encode_zstd_to_writer(source: &Path, output: impl Write) -> io::Result<()> {
        let mut input = File::open(source)?;
        let mut encoder = zstd::stream::write::Encoder::new(output, COMPRESSION_LEVEL)?;
        io::copy(&mut input, &mut encoder)?;
        encoder.finish()?;
        Ok(())
    }

    fn verify_zstd(path: &Path) -> io::Result<()> {
        let input = File::open(path)?;
        let mut decoder = zstd::stream::read::Decoder::new(input)?;
        let mut sink = io::sink();
        io::copy(&mut decoder, &mut sink)?;
        Ok(())
    }

    fn set_file_metadata(
        file: &File,
        modified: SystemTime,
        permissions: &Permissions,
    ) -> io::Result<()> {
        file.set_times(FileTimes::new().set_modified(modified))?;
        file.set_permissions(permissions.clone())
    }

    fn is_rollout_temp_file_name(name: &str) -> bool {
        let Some(stem) = name.strip_suffix(TEMP_SUFFIX) else {
            return false;
        };
        if let Some(random) = stem.strip_prefix("rollout-compress-") {
            return !random.is_empty() && random.bytes().all(|byte| byte.is_ascii_alphanumeric());
        }
        if !stem.starts_with("rollout-") {
            return false;
        }
        // Retain cleanup of the legacy compression temporary name.
        if stem.ends_with(".jsonl.zst") {
            return true;
        }
        let Some((_, process_and_counter)) = stem.rsplit_once(".jsonl.decompress.") else {
            return false;
        };
        let Some((process, counter)) = process_and_counter.split_once('.') else {
            return false;
        };
        [process, counter]
            .into_iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }

    async fn cleanup_stale_temp(entry: &tokio::fs::DirEntry, window: &SchedulingWindow<'_>) {
        if !is_rollout_temp_file_name(entry.file_name().to_str().unwrap_or_default()) {
            return;
        }
        let path = entry.path();
        let cleanup_path = path.clone();
        // The worker owns physical exclusion through unlink, including when its
        // async observer is cancelled while storage is blocked.
        let Some(task) = window.admit(|| {
            tokio::task::spawn_blocking(move || cleanup_stale_temp_blocking(&cleanup_path))
        }) else {
            return;
        };
        match task.await {
            Ok(Ok(true)) => metrics::temp_cleanup("removed"),
            Ok(Ok(false)) => {}
            result => {
                metrics::temp_cleanup("failed");
                warn!(?result, path = %path.display(), "stale rollout temporary cleanup deferred");
            }
        }
    }

    pub(super) fn cleanup_stale_temp_blocking(path: &Path) -> io::Result<bool> {
        let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
        if !is_rollout_temp_file_name(name) {
            return Ok(false);
        }
        // Materializers inherit the cold source's mtime before publication.
        // Age cannot establish that the corresponding producer has finished.
        let rollout = name
            .rsplit_once(".decompress.")
            .map(|(rollout, _)| rollout)
            .or_else(|| {
                name.strip_suffix(TEMP_SUFFIX)
                    .filter(|name| name.ends_with(".jsonl.zst"))
            });
        let _owner = if let Some(rollout) = rollout {
            match super::try_lock_rollout_for_maintenance(&path.with_file_name(rollout)) {
                Ok(owner) => Some(owner),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            }
        } else {
            None
        }; // Random compression stages are covered by the run marker.
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !metadata.is_file()
            || !SystemTime::now()
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age >= TEMP_FILE_STALE_AFTER)
        {
            return Ok(false);
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

mod metrics {
    use std::time::Duration;

    const FILE_COMPRESSED_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.compressed_bytes";
    const FILE_COUNTER: &str = "codex.rollout_compression.file";
    const FILE_DURATION_HISTOGRAM: &str = "codex.rollout_compression.file.duration_ms";
    const FILE_SOURCE_BYTES_HISTOGRAM: &str = "codex.rollout_compression.file.source_bytes";
    const FILE_COMPRESSION_RATIO_HISTOGRAM: &str =
        "codex.rollout_compression.file.compression_ratio";
    const MATERIALIZE_COUNTER: &str = "codex.rollout_compression.materialize";
    const RUN_COUNTER: &str = "codex.rollout_compression.run";
    const RUN_DURATION_HISTOGRAM: &str = "codex.rollout_compression.run.duration_ms";
    const RATIO_BASIS_POINTS: u128 = 10_000;
    const TEMP_CLEANUP_COUNTER: &str = "codex.rollout_compression.temp_cleanup";

    pub(super) fn file(outcome: &'static str) {
        counter(FILE_COUNTER, &[("outcome", outcome)]);
    }

    pub(super) fn file_duration(outcome: &'static str, duration: Duration) {
        duration_histogram(FILE_DURATION_HISTOGRAM, duration, &[("outcome", outcome)]);
    }

    pub(super) fn source_bytes(outcome: &'static str, bytes: u64) {
        histogram(
            FILE_SOURCE_BYTES_HISTOGRAM,
            saturating_i64(bytes),
            &[("outcome", outcome)],
        );
    }

    pub(super) fn compressed_bytes(outcome: &'static str, bytes: u64) {
        histogram(
            FILE_COMPRESSED_BYTES_HISTOGRAM,
            saturating_i64(bytes),
            &[("outcome", outcome)],
        );
    }

    pub(super) fn compression_ratio(
        outcome: &'static str,
        source_bytes: u64,
        compressed_bytes: u64,
    ) {
        if source_bytes == 0 {
            return;
        }
        // Keep the ratio histogram integer-valued while preserving sub-percent precision.
        let ratio = (u128::from(compressed_bytes) * RATIO_BASIS_POINTS) / u128::from(source_bytes);
        histogram(
            FILE_COMPRESSION_RATIO_HISTOGRAM,
            saturating_i64(ratio),
            &[("outcome", outcome)],
        );
    }

    pub(super) fn materialize(outcome: &'static str) {
        counter(MATERIALIZE_COUNTER, &[("outcome", outcome)]);
    }

    pub(super) fn run(status: &'static str) {
        counter(RUN_COUNTER, &[("status", status)]);
    }

    pub(super) fn run_duration(status: &'static str, duration: Duration) {
        duration_histogram(RUN_DURATION_HISTOGRAM, duration, &[("status", status)]);
    }

    pub(super) fn temp_cleanup(outcome: &'static str) {
        counter(TEMP_CLEANUP_COUNTER, &[("outcome", outcome)]);
    }

    fn counter(name: &str, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.counter(name, /*inc*/ 1, tags);
    }

    fn histogram(name: &str, value: i64, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.histogram(name, value, tags);
    }

    fn duration_histogram(name: &str, duration: Duration, tags: &[(&str, &str)]) {
        let Some(metrics) = codex_otel::global() else {
            return;
        };
        let _ = metrics.record_duration(name, duration, tags);
    }

    fn saturating_i64(value: impl TryInto<i64>) -> i64 {
        value.try_into().unwrap_or(i64::MAX)
    }
}

/// Returns the existing rollout path, preferring the plain `.jsonl` file over
/// its `.jsonl.zst` compressed sibling.
pub async fn existing_rollout_path(path: &Path) -> Option<PathBuf> {
    path::existing_rollout_path(path).await
}

/// Like [`existing_rollout_path`], but report filesystem errors if neither
/// spelling could be selected rather than treating them as missing.
pub async fn try_existing_rollout_path(path: &Path) -> std::io::Result<Option<PathBuf>> {
    path::try_existing_rollout_path(path).await
}

mod path {
    use std::ffi::OsStr;
    use std::io;
    use std::path::Path;
    use std::path::PathBuf;

    use super::COMPRESSED_SUFFIX;

    pub(super) fn compressed_rollout_path(path: &Path) -> PathBuf {
        if is_compressed_rollout_path(path) {
            return path.to_path_buf();
        }
        let mut file_name = path
            .file_name()
            .map(OsStr::to_os_string)
            .unwrap_or_else(|| OsStr::new("rollout.jsonl").to_os_string());
        file_name.push(COMPRESSED_SUFFIX);
        path.with_file_name(file_name)
    }

    pub(super) fn plain_rollout_path(path: &Path) -> PathBuf {
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            return path.to_path_buf();
        };
        let Some(plain_file_name) = file_name.strip_suffix(COMPRESSED_SUFFIX) else {
            return path.to_path_buf();
        };
        path.with_file_name(plain_file_name)
    }

    pub(super) fn is_compressed_rollout_path(path: &Path) -> bool {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.ends_with(".jsonl.zst"))
    }

    pub(super) async fn existing_rollout_path(path: &Path) -> Option<PathBuf> {
        try_existing_rollout_path(path).await.ok().flatten()
    }

    pub(super) async fn try_existing_rollout_path(path: &Path) -> io::Result<Option<PathBuf>> {
        let plain_path = plain_rollout_path(path);
        let plain_error = match probe_file(tokio::fs::metadata(&plain_path).await) {
            Ok(true) => return Ok(Some(plain_path)),
            result => result.err(),
        };
        let compressed_path = compressed_rollout_path(&plain_path);
        let compressed_probe = probe_file(tokio::fs::metadata(&compressed_path).await);
        select_compressed_path(compressed_path, compressed_probe, plain_error)
    }

    pub(super) fn try_existing_rollout_path_blocking(path: &Path) -> io::Result<Option<PathBuf>> {
        let plain_path = plain_rollout_path(path);
        let plain_error = match probe_file(std::fs::metadata(&plain_path)) {
            Ok(true) => return Ok(Some(plain_path)),
            result => result.err(),
        };
        let compressed_path = compressed_rollout_path(&plain_path);
        let compressed_probe = probe_file(std::fs::metadata(&compressed_path));
        select_compressed_path(compressed_path, compressed_probe, plain_error)
    }

    fn probe_file(metadata: io::Result<std::fs::Metadata>) -> io::Result<bool> {
        match metadata {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn select_compressed_path(
        compressed_path: PathBuf,
        compressed_probe: io::Result<bool>,
        plain_error: Option<io::Error>,
    ) -> io::Result<Option<PathBuf>> {
        match compressed_probe {
            Ok(true) => Ok(Some(compressed_path)),
            Ok(false) => plain_error.map_or(Ok(None), Err),
            Err(error) => Err(plain_error.unwrap_or(error)),
        }
    }
}

mod file_name {
    use super::COMPRESSED_SUFFIX;

    pub(super) fn parse_rollout_file_name(name: &str) -> Option<&str> {
        let name = name.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(name);
        if name.starts_with("rollout-") && name.ends_with(".jsonl") {
            Some(name)
        } else {
            None
        }
    }
}

mod reader {
    use std::fs::File;
    use std::io;
    use std::io::Read;
    use std::path::Path;

    use super::BlockingReaderState;
    use super::BlockingRolloutLineReader;
    use super::RolloutLineReader;
    use super::RolloutLineReaderInner;
    use super::path;

    pub(super) async fn open_once(path: &Path) -> io::Result<RolloutLineReader> {
        let path = path::try_existing_rollout_path(path)
            .await?
            .unwrap_or_else(|| path.to_path_buf());
        let source_path = path.clone();
        if path::is_compressed_rollout_path(path.as_path()) {
            let reader = tokio::task::spawn_blocking(move || {
                let input = File::open(path.as_path())?;
                let decoder = zstd::stream::read::Decoder::new(input)?;
                Ok::<_, io::Error>(io::BufReader::new(Box::new(decoder) as Box<dyn Read + Send>))
            })
            .await
            .map_err(io::Error::other)??;
            return Ok(RolloutLineReader {
                path: source_path,
                last_line_terminated: true,
                last_line_typed: false,
                wire_format: Default::default(),
                source_revision: None,
                source_only: false,
                exclude_context_replay: false,
                enroll_payloads: false,
                unresolved_payloads: 0,
                payload_versions: None,
                inner: RolloutLineReaderInner::Blocking(BlockingRolloutLineReader {
                    state: std::sync::Mutex::new(Some(BlockingReaderState {
                        reader,
                        partial: Vec::new(),
                        ready: Default::default(),
                        eof: false,
                        error: None,
                    })),
                    pending: None,
                }),
            });
        }
        let file = tokio::fs::File::open(path).await?;
        Ok(RolloutLineReader {
            path: source_path,
            last_line_terminated: true,
            last_line_typed: false,
            wire_format: Default::default(),
            source_revision: None,
            source_only: false,
            exclude_context_replay: false,
            enroll_payloads: false,
            unresolved_payloads: 0,
            payload_versions: None,
            inner: RolloutLineReaderInner::Plain {
                reader: tokio::io::BufReader::new(file),
                partial: Vec::new(),
            },
        })
    }
}

fn create_file_with_permissions(path: &Path, permissions: &Permissions) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.set_permissions(permissions.clone())?;
    Ok(file)
}

fn temp_path_for(path: &Path, operation: &str) -> PathBuf {
    let mut file_name = path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    file_name.push(format!(
        ".{operation}.{}.{counter}{TEMP_SUFFIX}",
        std::process::id()
    ));
    path.with_file_name(file_name)
}

