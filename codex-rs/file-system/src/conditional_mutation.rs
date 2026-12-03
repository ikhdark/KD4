use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::io::{self};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::FileExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Foundation::ERROR_INVALID_OWNER;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_RENAME_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;

use crate::directory_guard::create_pinned_new;
use crate::directory_guard::lock_normalized_directory_chain;
use crate::directory_guard::missing_guarded_root;
use crate::directory_guard::normalize_guarded_path;
use crate::directory_guard::open_pinned_existing;

/// Outcome of enforcing a preimage and applying a conditional file mutation.
#[derive(Debug)]
pub enum FileMutationOutcome {
    /// The operation succeeded. For an unretained Windows deletion, existing
    /// handles can keep the name delete-pending after the disposition is set.
    Committed,
    CommittedRetained {
        file: RetainedFile,
    },
    Unchanged,
    Conflict,
    /// Publication or rollback did not complete. Do not retry or restore over
    /// a competing writer. The retained path is the actual displaced object.
    RecoveryRequired {
        retained_path: PathBuf,
        message: String,
    },
    /// Publication completed, but disposal of the displaced object failed.
    /// The requested change must not be replayed to settle this cleanup.
    CommittedCleanupRequired {
        retained_path: PathBuf,
        message: String,
    },
}

/// Identity of an actual deleted object, not a byte-copy rollback preimage.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedFile {
    pub path: PathBuf,
    identity: RetainedFileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "format", rename_all = "camelCase")]
enum RetainedFileIdentity {
    FileIdInfoV2 { volume: u64, id: [u8; 16] },
    FatIndexV2 { volume: u32, index: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "file", rename_all = "camelCase")]
pub enum FileMutationRetention {
    #[default]
    None,
    RetainDeleted,
    RetainReplaced,
    CopySourceSecurity {
        source: codex_utils_path_uri::PathUri,
        expected: Vec<u8>,
    },
    RestoreDeleted(RetainedFile),
    DiscardDeleted(RetainedFile),
}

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
    Ok(Some(file))
}

/// Windows guarantee: deny concurrent write/delete opens on the actual old
/// object, compare under that mandatory share policy, then mutate that handle.
/// Replacement captures the old object and publishes with NO replace-existing
/// flag. There is a brief absent-name interval, never a torn file or overwrite
/// of a competing creator. Failures in that interval retain a recovery object.
/// A token that cannot install the old object's owner and DACL on a new file
/// can rewrite a single-link old object instead, but not when exact retention
/// was requested; see `rewrite_captured_original`.
pub fn mutate_file_if_matches(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_with_retention(path, expected, replacement, FileMutationRetention::None)
}

pub fn mutate_file_if_matches_with_retention(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    retention: FileMutationRetention,
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_impl(path, expected, replacement, retention, None)
}

/// Observe an access-denied delete disposition on the displaced file after
/// publishing its replacement. The observer runs with the mutation's guards
/// held and must not reenter operations that acquire them.
#[doc(hidden)]
pub fn mutate_file_if_matches_observing_displaced_delete_denial(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    mut on_access_denied: impl FnMut(),
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_impl(
        path,
        expected,
        replacement,
        FileMutationRetention::None,
        Some(&mut on_access_denied),
    )
}

struct PinnedStage {
    file: File,
    path: PathBuf,
    published: bool,
}

impl Drop for PinnedStage {
    fn drop(&mut self) {
        if !self.published {
            let _ = delete_handle(&self.file);
        }
    }
}

struct PinnedMutationTarget {
    directory: File,
    _ancestors: Vec<File>,
    name: OsString,
}

fn mutation_file_name(path: &Path) -> io::Result<&OsStr> {
    // Path::file_name elides trailing separators and dot components. Do not
    // reinterpret an explicit directory spelling as an ordinary file name.
    let terminal = path
        .as_os_str()
        .as_encoded_bytes()
        .rsplit(|byte| matches!(*byte, b'/' | b'\\'))
        .next();
    if matches!(terminal, Some(b"" | b"." | b"..")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "mutation target must end in a file name",
        ));
    }
    path.file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))
}

impl PinnedMutationTarget {
    fn new(path: &Path) -> io::Result<Self> {
        mutation_file_name(path)?;
        let normalized = normalize_guarded_path(path)?;
        let name = mutation_file_name(&normalized)?.to_os_string();
        let parent = normalized
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
        let mut ancestors = lock_normalized_directory_chain(parent)?;
        let directory = ancestors.pop().ok_or_else(missing_guarded_root)?;
        Ok(Self {
            directory,
            _ancestors: ancestors,
            name,
        })
    }

    fn open(&self, access: u32, share: u32) -> io::Result<File> {
        open_pinned_existing(&self.directory, &self.name, access, share, false)
    }

    fn stage(&self, parent: &Path) -> io::Result<PinnedStage> {
        let stage = tempfile::Builder::new()
            .disable_cleanup(true)
            .make_in(parent, |path| {
                create_pinned_new(
                    &self.directory,
                    mutation_file_name(path)?,
                    GENERIC_READ | GENERIC_WRITE | DELETE,
                    FILE_SHARE_READ,
                )
            })?;
        let (file, path) = stage.into_parts();
        Ok(PinnedStage {
            file,
            path: path.to_path_buf(),
            published: false,
        })
    }

    fn publish(&self, file: &File) -> io::Result<()> {
        rename_handle(file, &self.directory, &self.name)
    }

    fn capture(&self, file: &File, parent: &Path) -> io::Result<PathBuf> {
        // Use tempfile only for random names and collision retries. The
        // no-replace rename itself reserves the name in the pinned directory.
        let captured = tempfile::Builder::new()
            .prefix(".codex-patch-recovery-")
            .disable_cleanup(true)
            .make_in(parent, |path| {
                rename_handle(file, &self.directory, mutation_file_name(path)?)
            })?;
        Ok(captured.into_temp_path().to_path_buf())
    }

    fn acquire_capture(&self) -> io::Result<File> {
        // Match the advisory reader's canonical-parent bucket using the
        // parent object we will actually mutate, not another traversal of it.
        let parent = crate::confined_file::resolved_file_path(&self.directory)?;
        let lock_path = patch_capture_lock_path_for(&parent);
        acquire_patch_capture(open_patch_capture_lock(&lock_path)?)
    }
}

fn mutate_file_if_matches_impl(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    retention: FileMutationRetention,
    mut on_access_denied: Option<&mut dyn FnMut()>,
) -> io::Result<FileMutationOutcome> {
    let target = PinnedMutationTarget::new(path)?;
    let _capture = target.acquire_capture()?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    match &retention {
        FileMutationRetention::RestoreDeleted(file) => {
            if replacement.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "restore requires original bytes",
                ));
            }
            return settle_retained(
                path,
                &target,
                file,
                replacement.unwrap_or_default(),
                true,
                expected,
            );
        }
        FileMutationRetention::DiscardDeleted(file) => {
            if expected.is_none() || replacement.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "discard requires original bytes and no replacement",
                ));
            }
            return settle_retained(
                path,
                &target,
                file,
                expected.unwrap_or_default(),
                false,
                None,
            );
        }
        FileMutationRetention::RetainDeleted if expected.is_none() || replacement.is_some() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retention requires deletion of an existing file",
            ));
        }
        FileMutationRetention::RetainReplaced if expected.is_none() || replacement.is_none() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replacement retention requires an existing file and replacement bytes",
            ));
        }
        _ => {}
    }
    // An absent move destination inherits source security, not the parent's
    // broader defaults. Pin the compared source and its directory chain through
    // publication; inability to reproduce security fails before new bytes exist.
    let security_source = if let FileMutationRetention::CopySourceSecurity {
        source,
        expected: source_bytes,
    } = &retention
    {
        if expected.is_some() || replacement.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source-security copy requires an absent destination and replacement bytes",
            ));
        }
        let source = source.to_abs_path()?;
        let pinned_source = PinnedMutationTarget::new(source.as_path())?;
        let file = pinned_source.open(GENERIC_READ, FILE_SHARE_READ)?;
        if !preimage_matches(&file, source_bytes)? {
            return Ok(FileMutationOutcome::Conflict);
        }
        Some((source, file, pinned_source))
    } else {
        None
    };
    let mut old = match target.open(GENERIC_READ | DELETE, FILE_SHARE_READ) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let preimage = match (&old, expected) {
        (Some(file), Some(expected)) => {
            if !preimage_matches(file, expected)? {
                return Ok(FileMutationOutcome::Conflict);
            }
            Some(expected)
        }
        (None, None) => None,
        _ => return Ok(FileMutationOutcome::Conflict),
    };
    // Compare only after validating the opened preimage. Do not stage, rename,
    // rewrite or touch timestamps for an identical replacement (or absent delete).
    if preimage == replacement {
        return Ok(FileMutationOutcome::Unchanged);
    }
    let Some(replacement) = replacement else {
        if let Some(file) = &old {
            if retention == FileMutationRetention::RetainDeleted {
                let retained_path = target.capture(file, parent)?;
                return Ok(match retained_identity(file) {
                    Ok(identity) => FileMutationOutcome::CommittedRetained {
                        file: RetainedFile { path: retained_path, identity },
                    },
                    Err(error) => unidentified_capture(retained_path, error),
                });
            }
            delete_handle(file)?;
        }
        return Ok(FileMutationOutcome::Committed);
    };
    // Create relative to the pinned parent before any further pathname
    // operations. The held, no-delete-sharing child keeps the parent nonempty
    // while preserving security and while staging fallback recovery bytes.
    let mut staged = target.stage(parent)?;
    if let Some((source, _, _)) = &security_source {
        crate::atomic_write::copy_file_security(source.as_path(), &staged.path)?;
    }
    // Preserve Windows security before the replacement bytes exist.
    if let Some(expected) = preimage
        && let Err(denied) = crate::atomic_write::copy_file_security(path, &staged.path)
    {
        // The in-place rewrite republishes the original object with new
        // bytes. It cannot return that same object as an exact preimage.
        if retention == FileMutationRetention::RetainReplaced || !security_install_denied(&denied) {
            return Err(denied);
        }
        // Retain the stage while the fallback creates and settles its preimage.
        // The original's pin must close before the exclusive rewrite open.
        drop(old.take());
        return rewrite_captured_original(parent, &target, expected, replacement, denied);
    }
    staged.file.write_all(replacement)?;
    staged.file.flush()?;
    if let Some(file) = &old {
        staged.file.set_permissions(file.metadata()?.permissions())?;
    }
    let retained_path = old.as_ref().map(|file| target.capture(file, parent)).transpose()?;
    let retained_identity = if retention == FileMutationRetention::RetainReplaced
        && let (Some(file), Some(path)) = (&old, &retained_path)
    {
        match retained_identity(file) {
            Ok(identity) => Some(identity),
            Err(error) => return Ok(unidentified_capture(path.clone(), error)),
        }
    } else {
        None
    };
    let published = retry_transient_denial(|| target.publish(&staged.file));
    staged.published = published.is_ok();
    if let Err(error) = published {
        return match retained_path {
            Some(retained_path) => Ok(FileMutationOutcome::RecoveryRequired {
                retained_path,
                message: error.to_string(),
            }),
            None => Err(error),
        };
    }
    // Do not hold write/delete access on the published name during cleanup.
    drop(staged);
    if let (Some(identity), Some(path)) = (retained_identity, &retained_path) {
        return Ok(FileMutationOutcome::CommittedRetained {
            file: RetainedFile { path: path.clone(), identity },
        });
    }
    if let (Some(file), Some(retained_path)) = (&old, retained_path)
        && let Err(error) = retry_transient_denial(|| {
            let result = delete_handle(file);
            if let Some(observer) = on_access_denied.as_deref_mut()
                && result.as_ref().is_err_and(|error| {
                    error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                })
            {
                observer();
            }
            result
        })
    {
        return Ok(FileMutationOutcome::CommittedCleanupRequired {
            retained_path,
            message: error.to_string(),
        });
    }
    Ok(FileMutationOutcome::Committed)
}

fn unidentified_capture(retained_path: PathBuf, error: io::Error) -> FileMutationOutcome {
    FileMutationOutcome::RecoveryRequired {
        retained_path,
        message: format!("could not identify the captured file after rename: {error}"),
    }
}

fn retained_identity(file: &File) -> io::Result<RetainedFileIdentity> {
    let handle = file.as_raw_handle() as HANDLE;
    let mut full = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: The file owns the live handle and FileIdInfo writes this layout.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            full.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0
    {
        // SAFETY: FileIdInfo succeeded.
        let info = unsafe { full.assume_init() };
        if info.FileId.Identifier != [0; 16] {
            return Ok(RetainedFileIdentity::FileIdInfoV2 {
                volume: info.VolumeSerialNumber,
                id: info.FileId.Identifier,
            });
        }
    }

    // Only fall back where the legacy index identifies the file on this volume.
    // In particular, ReFS cannot safely use the legacy 64-bit field.
    let mut filesystem = [0u16; 32];
    // SAFETY: The filesystem-name output is writable; all other outputs are optional.
    if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let end = filesystem.iter().position(|unit| *unit == 0).unwrap_or(filesystem.len());
    if !matches!(String::from_utf16_lossy(&filesystem[..end]).as_str(), "FAT" | "FAT32" | "exFAT") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "filesystem did not provide a full file ID"));
    }

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file owns the live handle and info is writable.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "filesystem did not provide a file index"));
    }
    Ok(RetainedFileIdentity::FatIndexV2 { volume: info.dwVolumeSerialNumber, index })
}

fn settle_retained(
    path: &Path,
    target: &PinnedMutationTarget,
    retained: &RetainedFile,
    bytes: &[u8],
    restore: bool,
    expected: Option<&[u8]>,
) -> io::Result<FileMutationOutcome> {
    let mut displaced_effect = false;
    let result = (|| {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing original parent"))?;
        if retained.path.parent() != Some(parent)
            || !retained
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".codex-patch-recovery-"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retained object is outside its original recovery namespace",
            ));
        }
        let retained_name = normalize_guarded_path(&retained.path)?;
        let file = open_pinned_existing(
            &target.directory,
            mutation_file_name(&retained_name)?,
            GENERIC_READ | DELETE,
            FILE_SHARE_READ,
            false,
        )?;
        if retained_identity(&file)? != retained.identity
            || !preimage_matches(&file, bytes)?
        {
            return Err(io::Error::other(
                "retained object identity or bytes changed; refusing settlement",
            ));
        }
        if restore {
            let displaced = if let Some(expected) = expected {
                let current = target.open(GENERIC_READ | DELETE, FILE_SHARE_READ)?;
                if !preimage_matches(&current, expected)? {
                    return Ok(FileMutationOutcome::Conflict);
                }
                let captured = target.capture(&current, parent)?;
                displaced_effect = true;
                Some((current, captured))
            } else {
                None
            };
            // NO replace-existing, including a nonparticipating creator after deletion.
            if let Err(error) = retry_transient_denial(|| target.publish(&file)) {
                return Err(io::Error::other(format!(
                    "{error}; displaced replacement retained at {:?}",
                    displaced.as_ref().map(|(_, path)| path)
                )));
            }
            if let Some((current, captured)) = displaced
                && let Err(error) = retry_transient_denial(|| delete_handle(&current))
            {
                return Ok(FileMutationOutcome::CommittedCleanupRequired {
                    retained_path: captured,
                    message: format!("original restored but replacement cleanup failed: {error}"),
                });
            }
        } else {
            retry_transient_denial(|| delete_handle(&file))?;
        }
        Ok(FileMutationOutcome::Committed)
    })();
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) if !displaced_effect => Err(error),
        Err(error) => Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained.path.clone(),
            message: error.to_string(),
        }),
    }
}

/// Compare through the pinned handle using fixed scratch storage. Drain the
/// same bounded read after a mismatch so a later I/O failure still takes priority.
fn preimage_matches(file: &File, expected: &[u8]) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "conditional mutation requires an ordinary file",
        ));
    }
    if metadata.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "destination is read-only",
        ));
    }
    if metadata.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut reader = file.take(expected.len() as u64 + 1);
    let mut scratch = [0u8; 64 * 1024];
    let mut offset = 0usize;
    let mut matches = true;
    loop {
        let length = match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        matches &= expected
            .get(offset..)
            .is_some_and(|remaining| remaining.starts_with(&scratch[..length]));
        offset = offset.saturating_add(length);
    }
    Ok(matches && offset == expected.len())
}

/// The token cannot give a new file the old object's owner or DACL: setting
/// them needs WRITE_OWNER and WRITE_DAC on the staged file, and an owner other
/// than the token's own identities is not assignable without SeRestorePrivilege.
fn security_install_denied(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(ERROR_INVALID_OWNER as i32)
}

/// Fallback for tokens that cannot install the old object's security on a new
/// file. A write-restricted sandbox token stages a file owned by the sandbox
/// identity, and its writable-root grants carry neither WRITE_OWNER nor
/// WRITE_DAC, so the replaced file's owner and DACL cannot be reproduced.
///
/// The old object itself receives the new bytes instead, so its owner, group,
/// DACL, attributes and streams never change. No other handle with data access
/// can coexist with the exclusive handle, so nobody observes partial bytes. The
/// bytes change only while the object is captured under a recovery name, so the
/// name never shows a torn file and a competing creator is never replaced. A
/// complete preimage copy exists until the object is republished, so a killed
/// writer cannot lose the original bytes. Linked objects keep the fail-closed
/// error: an in-place rewrite would also change their other names.
fn rewrite_captured_original(
    parent: &Path,
    target: &PinnedMutationTarget,
    expected: &[u8],
    replacement: &[u8],
    denied: io::Error,
) -> io::Result<FileMutationOutcome> {
    let file = match target.open(GENERIC_READ | GENERIC_WRITE | DELETE, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(FileMutationOutcome::Conflict);
        }
        // Another open handle: keep the fail-closed result instead of waiting.
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
            return Err(io::Error::new(
                denied.kind(),
                format!("{denied}; in-place rewrite needs exclusive access: {error}"),
            ));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("opening original for in-place rewrite: {error}"),
            ));
        }
    };
    // The pin closed before this exclusive open: compare again under this handle.
    if !preimage_matches(&file, expected)? {
        return Ok(FileMutationOutcome::Conflict);
    }
    if link_count(&file)? != 1 {
        return Err(denied);
    }
    let mut preimage = crate::atomic_write::create_preimage_with_source_dacl(&file, parent)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("creating source-DACL preimage: {error}"),
            )
        })?;
    preimage.write_all(expected).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("writing source-DACL preimage: {error}"),
        )
    })?;
    // Capture: the name stays absent until this same object is published back.
    let retained = target.capture(&file, parent)?;
    let failure = match overwrite(&file, replacement) {
        Ok(()) => match target.publish(&file) {
            Ok(()) => return Ok(FileMutationOutcome::Committed),
            Err(error) => error,
        },
        Err(error) => error,
    };
    restore_captured_original(&file, target, retained, expected, preimage, failure)
}

/// After a failure inside the capture interval, puts the original bytes back
/// into the actual object and republishes it. Whenever the name is not restored,
/// that actual object is the recovery object; the complete preimage copy is kept
/// beside it only when the object itself could not be restored.
fn restore_captured_original(
    file: &File,
    target: &PinnedMutationTarget,
    retained: PathBuf,
    expected: &[u8],
    preimage: crate::atomic_write::SourceDaclPreimage,
    failure: io::Error,
) -> io::Result<FileMutationOutcome> {
    if let Err(restore) = overwrite(file, expected) {
        let copy = keep_preimage_copy(preimage);
        return Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained,
            message: format!(
                "{failure}; restoring the original bytes failed ({restore}); the retained file may hold replacement bytes; the complete original bytes are at {}",
                copy.display()
            ),
        });
    }
    match target.publish(file) {
        // Fully rolled back: the same object holds the same bytes at its name.
        Ok(()) => Err(failure),
        Err(publish) => Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained,
            message: format!("{failure}; republishing the restored original failed: {publish}"),
        }),
    }
}

/// Keeps the complete preimage copy even if clearing its temporary attribute fails.
fn keep_preimage_copy(copy: crate::atomic_write::SourceDaclPreimage) -> PathBuf {
    match copy.into_temp_path().keep() {
        Ok(path) => path,
        Err(error) => {
            let mut path = error.path;
            path.disable_cleanup(true);
            path.to_path_buf()
        }
    }
}

/// Writes `bytes` over the whole object through `file`. Growing first allocates
/// the space, so a full volume normally fails before any existing byte changes.
fn overwrite(file: &File, bytes: &[u8]) -> io::Result<()> {
    let length = bytes.len() as u64;
    if file.metadata()?.len() < length {
        file.set_len(length)?;
    }
    let mut written = 0;
    while written < bytes.len() {
        match file.seek_write(&bytes[written..], written as u64) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    file.set_len(length)
}

fn link_count(file: &File) -> io::Result<u32> {
    let handle = file.as_raw_handle() as HANDLE;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` keeps the handle live and `information` is writable for the call.
    if unsafe { GetFileInformationByHandle(handle, &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(information.nNumberOfLinks)
}

/// Scanners and other short-lived holders of a mapped section or handle deny
/// publication and cleanup briefly after a write. Retry only those denials,
/// within a bound, before reporting the retained recovery object.
fn retry_transient_denial(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for delay_ms in [10, 40, 100, 250] {
        match operation() {
            Err(error)
                if error.raw_os_error().is_some_and(|code| {
                    code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32
                }) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    operation()
}

fn delete_handle(file: &File) -> io::Result<()> {
    let mut info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the owned handle has DELETE access and info has the exact native layout.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&mut info as *mut FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ABI of the WDK IO_STATUS_BLOCK: a status/pointer union followed by ULONG_PTR.
#[repr(C)]
struct RenameIoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtSetInformationFile(
        file_handle: HANDLE,
        io_status_block: *mut RenameIoStatusBlock,
        file_information: *const std::ffi::c_void,
        length: u32,
        information_class: i32,
    ) -> NTSTATUS;
}

const NATIVE_FILE_RENAME_INFORMATION: i32 = 10;

fn rename_handle(file: &File, directory: &File, destination: &OsStr) -> io::Result<()> {
    let name: Vec<u16> = destination.encode_wide().collect();
    if name.is_empty()
        || matches!(name.as_slice(), [0x2e] | [0x2e, 0x2e])
        || name.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded rename requires one native child name",
        ));
    }
    // The native FILE_RENAME_INFORMATION has the same layout as
    // FILE_RENAME_INFO, but accepts an open root handle with a counted name.
    let bytes = std::mem::offset_of!(FILE_RENAME_INFO, FileName) + (name.len() + 1) * 2;
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let mut status_block = RenameIoStatusBlock {
        status_or_pointer: 0,
        information: 0,
    };
    // SAFETY: pointer-aligned storage includes the counted filename. Zero
    // initialization sets ReplaceIfExists=false. Both synchronous handles and
    // the writable status block remain live throughout the call.
    let status = unsafe {
        (*info).RootDirectory = directory.as_raw_handle();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*info).FileName.as_mut_ptr(), name.len());
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            info.cast(),
            bytes as u32,
            NATIVE_FILE_RENAME_INFORMATION,
        )
    };
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS and uses no pointers.
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status) as i32
        }));
    }
    Ok(())
}
