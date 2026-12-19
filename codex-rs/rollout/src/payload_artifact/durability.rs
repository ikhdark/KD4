use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

const MAX_CONCURRENT_PAYLOAD_SYNCS: usize = 8;

// Path ordering deduplicates payloads within one rollout. Each value Arc
// identifies one enrollment, independently of both the path and the file version.
type PendingPayloads = Mutex<BTreeMap<Arc<Path>, Arc<PayloadEnrollment>>>;

struct PayloadEnrollment {
    pre_synced: Option<PayloadBodyVersion>,
}

// Only a successful no-clobber publication supplies this proof. Length and
// timestamps alone do not identify a file after replacement; identity alone
// would not detect a later in-place change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PayloadBodyVersion {
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    version: (u64, i64, i64, i64, i64),
    #[cfg(windows)]
    identity: (u64, [u8; 16]),
    #[cfg(windows)]
    version: (u64, i64, i64, i64),
}

impl PayloadBodyVersion {
    #[cfg(unix)]
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        (metadata.is_file() && metadata.ino() != 0).then(|| Self {
            identity: (metadata.dev(), metadata.ino()),
            version: (
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }

    pub(super) fn from_file(file: &std::fs::File) -> Option<Self> {
        #[cfg(unix)]
        return Self::from_metadata(&file.metadata().ok()?);

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            use windows_sys::Win32::Storage::FileSystem::FILE_BASIC_INFO;
            use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
            use windows_sys::Win32::Storage::FileSystem::FileBasicInfo;
            use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
            use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

            let metadata = file.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            let handle = file.as_raw_handle().cast();
            let mut identity = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
            let mut basic = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
            // SAFETY: both output buffers match their information class, and
            // the file owns a live handle for the duration of the calls.
            let (identity, basic) = unsafe {
                if GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    identity.as_mut_ptr().cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                ) == 0
                    || GetFileInformationByHandleEx(
                        handle,
                        FileBasicInfo,
                        basic.as_mut_ptr().cast(),
                        std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                    ) == 0
                {
                    return None;
                }
                (identity.assume_init(), basic.assume_init())
            };
            let id = identity.FileId.Identifier;
            (id != [0; 16] && basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(
                Self {
                    identity: (identity.VolumeSerialNumber, id),
                    version: (
                        metadata.len(),
                        basic.CreationTime,
                        basic.LastWriteTime,
                        basic.ChangeTime,
                    ),
                }
            )
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = file;
            None
        }
    }

    pub(super) fn at_path(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        return Self::from_metadata(&std::fs::symlink_metadata(path).ok()?);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(path)
                .ok()?;
            Self::from_file(&file)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            None
        }
    }
}

#[derive(Default)]
struct PendingRollout {
    owners: usize,
    payloads: Arc<PendingPayloads>,
}

fn pending_sync() -> &'static Mutex<BTreeMap<PathBuf, PendingRollout>> {
    // Only owner counts and state handles are touched under this registry lock.
    // Never take a rollout's payload lock or drop its set while holding it.
    static PENDING: OnceLock<Mutex<BTreeMap<PathBuf, PendingRollout>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

/// Custody spans handle recovery and accepted blocking publications. A successor
/// writer re-enrolls persisted references; a failed barrier keeps this owner alive.
#[derive(Debug)]
pub(crate) struct PayloadSyncOwner {
    rollout: PathBuf,
}

impl PayloadSyncOwner {
    pub(crate) fn new(path: &Path) -> Arc<Self> {
        let rollout = crate::compression::plain_rollout_path(path);
        pending_sync()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(rollout.clone())
            .or_default()
            .owners += 1;
        Arc::new(Self { rollout })
    }
}

impl Drop for PayloadSyncOwner {
    fn drop(&mut self) {
        let retired = {
            let mut registry = pending_sync().lock().unwrap_or_else(PoisonError::into_inner);
            let Some(state) = registry.get_mut(&self.rollout) else {
                return;
            };
            state.owners -= 1;
            if state.owners != 0 {
                return;
            }
            registry.remove(&self.rollout)
        };
        drop(retired);
    }
}

/// Sync payloads before their rollout references. Failed barriers retain their
/// work; concurrent publications retain newer enrollments for the next barrier.
/// Returns (enrollments covered, body syncs executed) on full success only.
pub(crate) async fn sync_payload_artifacts(path: &Path) -> io::Result<(usize, usize)> {
    #[cfg(unix)]
    let directory = super::root(path);
    let rollout = crate::compression::plain_rollout_path(path);
    tokio::task::spawn_blocking(move || {
        let payloads = pending_sync()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&rollout)
            .map(|state| Arc::clone(&state.payloads));
        let Some(payloads) = payloads else {
            return Ok((0, 0));
        };
        let pending = payloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(path, entry)| (Arc::clone(path), Arc::clone(entry)))
            .collect::<Vec<_>>();
        // Don't keep the full set alive during I/O after its last owner leaves.
        // An old barrier cannot acknowledge a successor's re-enrolled payloads.
        let generation = Arc::downgrade(&payloads);
        drop(payloads);
        if pending.is_empty() {
            return Ok((0, 0));
        }
        // Verify the published identity before skipping any body flush. Keep
        // all enrollments pending until the namespace barrier also succeeds.
        let unsynced = pending
            .iter()
            .filter(|(path, entry)| {
                !entry.pre_synced.as_ref().is_some_and(|version| {
                    PayloadBodyVersion::at_path(path).as_ref() == Some(version)
                })
            })
            .map(|(path, _)| Arc::clone(path))
            .collect::<Vec<_>>();
        sync_payload_files(&unsynced, MAX_CONCURRENT_PAYLOAD_SYNCS, |path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?
                .sync_all()
        })?;
        #[cfg(unix)]
        std::fs::File::open(&directory)?.sync_all()?;
        if let Some(payloads) = generation.upgrade() {
            let mut current = payloads.lock().unwrap_or_else(PoisonError::into_inner);
            for (path, enrolled) in &pending {
                let key = path.as_ref();
                if current.get(key).is_some_and(|entry| Arc::ptr_eq(entry, enrolled)) {
                    current.remove(key);
                }
            }
        }
        Ok((pending.len(), unsynced.len()))
    })
    .await
    .map_err(io::Error::other)?
}

/// Independent immutable payloads can sync concurrently, but the rollout must
/// wait for every worker. No registry lock is held during I/O; cancellation of
/// the async observer leaves this blocking barrier and its acknowledgements owned.
fn sync_payload_files(
    pending: &[Arc<Path>],
    parallelism: usize,
    sync_file: impl Fn(&Path) -> io::Result<()> + Sync,
) -> io::Result<()> {
    let workers = parallelism
        .clamp(1, MAX_CONCURRENT_PAYLOAD_SYNCS)
        .min(pending.len());
    if workers <= 1 {
        return pending
            .iter()
            .try_for_each(|path| sync_file(path.as_ref()));
    }
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let mut result = Ok(());
        for chunk in pending.chunks(pending.len().div_ceil(workers)) {
            let sync_file = &sync_file;
            match std::thread::Builder::new().spawn_scoped(scope, move || {
                chunk.iter().try_for_each(|path| sync_file(path.as_ref()))
            }) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        // Join successful siblings even after a failure or panic. A failed
        // barrier acknowledges nothing, so an explicit retry is lossless.
        for handle in handles {
            let joined = handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("payload sync worker panicked")));
            if result.is_ok() {
                result = joined;
            }
        }
        result
    })
}

pub(super) fn enroll_payload_path_for_sync(path: &Path, destination: PathBuf) {
    enroll_payload_for_sync(path, destination, None);
}

pub(super) fn enroll_payload_for_sync(
    path: &Path,
    destination: PathBuf,
    pre_synced: Option<PayloadBodyVersion>,
) {
    // A cold reader can observe the compressed representation. All custody
    // and durable barriers use the same materialized plain rollout key.
    let rollout = crate::compression::plain_rollout_path(path);
    let payloads = Arc::clone(
        &pending_sync()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(rollout)
            .or_default()
            .payloads,
    );
    // Publication and append preflight hold an owner across this handoff, so
    // the state cannot retire between lookup and enrollment.
    let destination = Arc::<Path>::from(destination);
    let replaced = payloads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(destination, Arc::new(PayloadEnrollment { pre_synced }));
    drop(replaced);
}
