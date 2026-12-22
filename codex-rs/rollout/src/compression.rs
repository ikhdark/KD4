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

mod metrics;
mod movement;
mod path;
mod reader;
mod worker;

pub use movement::lock_rollout_moves;
pub use movement::move_rollout_to_directory;
pub use movement::move_rollout_to_directory_with_owner;
pub use movement::open_regular_rollout_identity_file;
use movement::open_rollout_duplicate;
use movement::remove_owned_rollout_file;
pub use movement::restore_staged_rollout_no_replace;
pub use movement::rollout_files_same_identity;
use movement::rollout_handles_same_identity;
use movement::rollouts_have_identical_bytes;
pub use movement::try_lock_rollout_moves;
pub use path::existing_rollout_path;
pub(crate) use path::parse_rollout_file_name;
pub use path::plain_rollout_path;
pub use path::try_existing_rollout_path;
pub use reader::RolloutLineReader;
pub(crate) use reader::open_rollout_file_with_retry;
pub use reader::open_rollout_line_reader;
pub(crate) use reader::scan_input;

const LOG_TARGET: &str = module_path!();

const COMPRESSED_SUFFIX: &str = ".zst";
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

/// Shared per-rollout lock held while an append handle remains open.
///
/// Compression takes the corresponding exclusive lock before inspecting or
/// replacing either physical representation.
pub(crate) struct RolloutAppendLock {
    _file: File,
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
    open_lock_file(rollout_lock_path(path, "lock").as_path())
}

fn open_rollout_write_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file(rollout_lock_path(path, "write.lock").as_path())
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

fn rollout_lock_path(path: &Path, suffix: &str) -> PathBuf {
    let plain_path = plain_rollout_path(path);
    let file_name = plain_path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsStr::new("rollout").to_os_string());
    plain_path.with_file_name(format!(".{}.{suffix}", file_name.to_string_lossy()))
}

pub(crate) fn materialize_rollout_for_append_locked(path: &Path) -> io::Result<PathBuf> {
    let plain_path = plain_rollout_path(path);
    let compressed_path = path::compressed_rollout_path(&plain_path);
    if plain_path.try_exists()? {
        reconcile_append_representations(&plain_path, &compressed_path)?;
        metrics::materialize(metrics::Materialization::PlainExists);
        return Ok(plain_path);
    }
    if !compressed_path.try_exists()? {
        metrics::materialize(metrics::Materialization::Missing);
        return Ok(plain_path);
    }

    let temp_path = temp_path_for(plain_path.as_path(), "decompress");
    if let Some(parent) = plain_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let result: io::Result<()> = (|| {
        let input = open_rollout_duplicate(&compressed_path)?;
        let compressed_metadata = input.metadata()?;
        let modified = compressed_metadata.modified()?;
        let permissions = compressed_metadata.permissions();
        {
            let mut decoder = zstd::stream::read::Decoder::new(&input)?;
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
            remove_owned_rollout_file(&compressed_path, &input)
        } else {
            reconcile_append_representations(&plain_path, &compressed_path)
        }
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(temp_path.as_path());
        if err.kind() == io::ErrorKind::NotFound && plain_path.exists() {
            reconcile_append_representations(&plain_path, &compressed_path)?;
            metrics::materialize(metrics::Materialization::MaterializedConcurrently);
            return Ok(plain_path);
        }
        metrics::materialize(metrics::Materialization::Failed);
        tracing::warn!(path = %plain_path.display(), error = %err, "rollout materialization failed");
        return Err(err);
    }
    metrics::materialize(metrics::Materialization::Decompressed);
    Ok(plain_path)
}

/// Preflight is advisory; repeat under the physical lock before staging.
/// A hidden sibling is not automatically safe to retire.
pub fn rollout_files_for_deletion(plain: &Path) -> io::Result<Vec<PathBuf>> {
    let compressed = path::compressed_rollout_path(plain);
    let mut copies = Vec::new();
    for path in [plain, compressed.as_path()] {
        match open_rollout_duplicate(path) {
            Ok(file) => copies.push((path, file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    if let [(first, a), (second, b)] = copies.as_slice()
        && !rollouts_have_identical_bytes((first, a), (second, b))?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "conflicting rollout representations; both copies retained",
        ));
    }
    for (path, file) in &copies {
        if !rollout_handles_same_identity(&open_rollout_duplicate(path)?, file)? {
            return Err(io::Error::other("rollout changed before deletion"));
        }
    }
    Ok(copies.into_iter().map(|(path, _)| path.to_owned()).collect())
}

// The append owner already holds the representation and byte-write locks.
// An interrupted cleanup can leave an identical pair. Never make an
// ambiguous pair diverge, and never discard bytes from a conflicting pair.
fn reconcile_append_representations(plain: &Path, compressed: &Path) -> io::Result<()> {
    let compressed_file = match open_rollout_duplicate(compressed) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let plain_file = open_rollout_duplicate(plain)?;
    if !rollouts_have_identical_bytes((plain, &plain_file), (compressed, &compressed_file))?
        || !rollout_handles_same_identity(&open_rollout_duplicate(plain)?, &plain_file)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "conflicting rollout representations; both copies retained",
        ));
    }
    remove_owned_rollout_file(compressed, &compressed_file)
}

fn persist_temp_file_noclobber(temp_path: &Path, destination: &Path) -> io::Result<bool> {
    let temp_path = tempfile::TempPath::try_from_path(temp_path)?;
    match temp_path.persist_noclobber(destination) {
        Ok(()) => Ok(true),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.error),
    }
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
        let plain_file_name = parse_rollout_file_name(file_name)?.to_string();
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

/// Blocking counterpart of [`existing_rollout_path`] for scans already off the executor.
pub(crate) fn existing_rollout_path_blocking(path: &Path) -> Option<PathBuf> {
    path::try_existing_rollout_path_blocking(path).ok().flatten()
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

