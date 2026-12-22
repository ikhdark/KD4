//! Shared admission for native readers and writers during the patch capture interval.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::path::PathBuf;

thread_local! {
    /// Canonical parent spellings reused inside one [`with_guard_memo`] scope.
    static CANONICAL_PARENT_MEMO: std::cell::RefCell<Option<std::collections::HashMap<PathBuf, PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run one blocking batch of guarded probes (for example an executable lookup's
/// PATH x PATHEXT candidates) while reusing each parent directory's canonical
/// spelling for the patch-capture admission guard, instead of canonicalizing
/// the same parent once per candidate. The memo lives only for this call on this
/// thread; nested scopes share it. Probed paths themselves are not cached.
pub fn with_guard_memo<T>(operation: impl FnOnce() -> T) -> T {
    if CANONICAL_PARENT_MEMO.with(|memo| memo.borrow().is_some()) {
        return operation();
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CANONICAL_PARENT_MEMO.with(|memo| *memo.borrow_mut() = None);
        }
    }
    CANONICAL_PARENT_MEMO.with(|memo| *memo.borrow_mut() = Some(Default::default()));
    let _reset = Reset;
    operation()
}

fn canonical_parent(parent: &Path) -> io::Result<PathBuf> {
    if let Some(found) = CANONICAL_PARENT_MEMO
        .with(|memo| memo.borrow().as_ref().and_then(|memo| memo.get(parent).cloned()))
    {
        return Ok(found);
    }
    let canonical = std::fs::canonicalize(parent)?;
    CANONICAL_PARENT_MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.insert(parent.to_path_buf(), canonical.clone());
        }
    });
    Ok(canonical)
}

// Native readers must not mistake the deliberate capture/publication interval
// for stable absence. Keep this advisory namespace outside the workspace and
// never unlink a lock file while another process can still own its inode.
fn patch_capture_lock_path(path: &Path) -> io::Result<PathBuf> {
    let parent = canonical_parent(
        path.parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?,
    )?;
    Ok(patch_capture_lock_path_for(&parent))
}

fn patch_capture_lock_path_for(parent: &Path) -> PathBuf {
    use std::hash::Hash;
    use std::hash::Hasher;
    // A short leaf alias can disappear with its long name during capture.
    // Guard the directory namespace so either spelling still finds the lock.
    let identity = parent.to_string_lossy().to_lowercase();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    identity.hash(&mut hash);
    // Bound the shared namespace without ever unlinking a live lock.
    // Collisions conservatively return transient contention, not absence.
    patch_capture_directory().join(patch_capture_bucket(hash.finish() & (PATCH_CAPTURE_BUCKETS - 1)))
}

const PATCH_CAPTURE_BUCKETS: u64 = 0x1000;

fn patch_capture_directory() -> PathBuf {
    std::env::temp_dir().join("codex-patch-capture-v2")
}

fn patch_capture_bucket(bucket: u64) -> String {
    format!("{bucket:03x}.lock")
}

fn open_patch_capture_file(path: &Path) -> io::Result<File> {
    let lock_path = patch_capture_lock_path(path)?;
    open_patch_capture_lock(&lock_path)
}

fn open_patch_capture_lock(lock_path: &Path) -> io::Result<File> {
    // LockFileEx needs read OR write access, even for an exclusive lock. Never
    // request write access for an existing admission object: read-only agents
    // may read source files but cannot write this shared temp namespace.
    match File::open(lock_path) {
        Ok(file) => return Ok(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(
        lock_path
            .parent()
            .ok_or_else(|| io::Error::other("capture lock has no parent"))?,
    )?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
}

/// Initialize only the temp-side admission object before entering a sandbox.
/// The returned path may be granted read access; it contains no source bytes.
pub fn prepare_patch_capture(path: &Path) -> io::Result<PathBuf> {
    let resolved = crate::atomic_write::resolve_symlink_write_paths(path)?;
    let lock_path = patch_capture_lock_path(&resolved.write_path)?;
    drop(open_patch_capture_lock(&lock_path)?);
    Ok(lock_path)
}

/// Initialize every admission bucket before a sandboxed helper guards paths
/// unknown here, so it only opens existing locks read-only, and return the
/// directory it may be granted read access to. Blocking. Buckets are created
/// without truncation; one left missing fails only a probe that needs it. A
/// complete listing is trusted until the directory's last-write time changes,
/// as deleting any bucket (such as temp cleanup) does.
pub fn prepare_patch_capture_namespace() -> io::Result<PathBuf> {
    static PREPARED: std::sync::Mutex<Option<(PathBuf, std::time::SystemTime)>> =
        std::sync::Mutex::new(None);
    let directory = patch_capture_directory();
    let modified = || std::fs::metadata(&directory)?.modified();
    // Concurrent helper launches share one listing.
    let mut prepared = PREPARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(current) = modified()
        && prepared
            .as_ref()
            .is_some_and(|(path, at)| *path == directory && *at == current)
    {
        return Ok(directory);
    }
    std::fs::create_dir_all(&directory)?;
    // Sampled before listing, so a deletion racing the listing changes it.
    let listed_at = modified()?;
    let existing = std::fs::read_dir(&directory)?
        .flatten()
        .map(|entry| entry.file_name())
        .collect::<std::collections::HashSet<_>>();
    let mut missing = false;
    for bucket in (0..PATCH_CAPTURE_BUCKETS).map(patch_capture_bucket) {
        if !existing.contains(std::ffi::OsStr::new(&bucket)) {
            missing = true;
            let _ = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join(bucket));
        }
    }
    // Creating buckets changed the time; the next call records the settled listing.
    *prepared = (!missing).then(|| (directory.clone(), listed_at));
    Ok(directory)
}

/// Nonblocking capture admission for cooperating native writers. This is not
/// exclusion against arbitrary editors, nor permission to overwrite a name.
pub fn try_acquire_patch_capture(path: &Path) -> io::Result<File> {
    acquire_patch_capture(open_patch_capture_file(path)?)
}

/// The mutation owner resolves this parent through its pinned directory handle.
pub(super) fn acquire_for_resolved_parent(parent: &Path) -> io::Result<File> {
    let lock_path = patch_capture_lock_path_for(parent);
    acquire_patch_capture(open_patch_capture_lock(&lock_path)?)
}

fn acquire_patch_capture(file: File) -> io::Result<File> {
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "native patch capture is in progress; retry after its owner finishes",
            )
        } else {
            error
        }
    })?;
    Ok(file)
}

/// Pins native open admission, not a multi-file snapshot. Both readers and
/// writers create the temp-only lock before admission, closing the first-writer
/// race. Temp storage failures fail closed; contention is WouldBlock, not absence.
pub fn guard_patch_read(path: &Path) -> io::Result<Option<File>> {
    let resolved = crate::atomic_write::resolve_symlink_write_paths(path)?;
    // Volume/share roots have no replaceable directory entry. Metadata discovery
    // still needs to inspect them, but there is no parent/name capture to guard.
    if resolved.write_path.is_absolute() && resolved.write_path.parent().is_none() {
        return Ok(None);
    }
    let file = match open_patch_capture_file(&resolved.write_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    lock_shared(file).map(Some)
}

pub(super) fn guard_read_for_resolved_parent(parent: &Path) -> io::Result<File> {
    let lock_path = patch_capture_lock_path_for(parent);
    lock_shared(open_patch_capture_lock(&lock_path)?)
}

fn lock_shared(file: File) -> io::Result<File> {
    fs2::FileExt::try_lock_shared(&file).map_err(|error| {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "native patch capture is in progress; this read does not establish that the file is absent",
            )
        } else {
            error
        }
    })?;
    Ok(file)
}
