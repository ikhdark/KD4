//! Private on-disk indirection; public rollout readers still return full records.
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::io;
use std::io::BufRead;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

mod collection;
mod plain_replay;
mod replay_chunks;
mod replay_wire_splice;
pub use collection::{collect_home_payloads, home_retention_enabled};

const MAX_PAYLOAD_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const INLINE_BYTES: usize = 8 * 1024;
pub(crate) const KIND: &str = "rollout_payload_artifact";
pub(crate) const KIND_BYTES: &[u8] = KIND.as_bytes();
/// Directory beside the session collections that holds referenced bodies.
pub(crate) const PAYLOAD_DIRECTORY: &str = "rollout-payloads";
const MAX_CONCURRENT_PAYLOAD_SYNCS: usize = 8;

/// A reference is the small fixed-shape record `store_value` writes, always far
/// below the inline threshold. A longer line that only mentions the kind (tool
/// output quoting this source, for example) is ordinary history: classify it
/// without a JSON parse or a blocking-pool hop.
pub(crate) fn may_be_reference(line: &str) -> bool {
    line.len() < INLINE_BYTES && line.contains(KIND)
}

/// Only the initial v2 session metadata may reuse a detached v1 body.
/// This is a wire-envelope check; length, hash and body type are verified
/// by the same hydrator that reads v1 references.
pub(crate) fn is_detached_session_meta_marker(reference: &serde_json::Value) -> bool {
    reference.as_object().is_some_and(|fields| fields.len() == 4)
        && reference["format_version"].as_u64()
            == Some(u64::from(codex_protocol::protocol::TYPED_ROLLOUT_FORMAT_VERSION))
        && reference["timestamp"].is_string()
        && reference["type"] == KIND
        && reference["payload"]["item_type"] == "session_meta"
}

/// Operational history does not consume diagnostic request/context snapshots.
/// Recognize only a well-formed current reference; unknown formats and damaged
/// references still go through the canonical reader and its error handling.
/// Full diagnostic/export readers never use this exclusion.
pub(crate) fn is_context_replay_reference(line: &str) -> bool {
    if !may_be_reference(line) || !line.contains("context_replay") {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct Reference<'a> {
        timestamp: &'a str,
        format_version: u32,
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        payload: Payload<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Payload<'a> {
        sha256: &'a str,
        bytes: u64,
        item_type: &'a str,
    }
    if line.contains(replay_chunks::KEY)
        && !serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|r| replay_chunks::manifest(&r["payload"]).is_ok())
    {
        return false;
    }
    let Ok(reference) = serde_json::from_str::<Reference<'_>>(line) else {
        return false;
    };
    reference.kind == KIND
        && reference.format_version == codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION
        && !reference.timestamp.is_empty()
        && reference.payload.item_type == "context_replay"
        && reference.payload.bytes > 0
        && reference.payload.sha256.len() == 64
        && reference.payload.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadDependencyVersion {
    pub(crate) path: PathBuf,
    absent_selector: bool,
    stamp: DependencyStamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DependencyStamp {
    Present(PayloadBodyVersion),
    Missing,
    Unknown,
}

/// A native change stamp for one resolved physical rollout, used only to
/// reuse an already decoded, version-scoped read projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutHistoryVersion {
    physical: PathBuf,
    stamp: PayloadBodyVersion,
}

impl RolloutHistoryVersion {
    pub async fn read(path: &Path) -> Option<Self> {
        let physical = crate::try_existing_rollout_path(path).await.ok().flatten()?;
        tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            let mut file = crate::open_regular_rollout_identity_file(&physical).ok()?;
            let stamp = PayloadBodyVersion::from_file(&file)?;
            if physical.extension().is_some_and(|extension| extension == "jsonl") {
                file.seek(std::io::SeekFrom::End(-1)).ok()?;
                let mut tail = [0];
                file.read_exact(&mut tail).ok()?;
                // Never cache a projection of an unterminated live append.
                if tail != [b'\n'] || PayloadBodyVersion::from_file(&file)? != stamp {
                    return None;
                }
            }
            Some(Self { physical, stamp })
        }).await.ok().flatten()
    }
}

fn dependency_stamp(path: &Path) -> DependencyStamp {
    if let Some(version) = PayloadBodyVersion::at_path(path) {
        DependencyStamp::Present(version)
    } else if matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        DependencyStamp::Missing
    } else {
        // An inaccessible or unsupported file is not a stable absence.
        DependencyStamp::Unknown
    }
}

fn objects(directory: &Path, p: &serde_json::Value) -> io::Result<Vec<(PathBuf, u64)>> {
    let hash = p["sha256"]
        .as_str()
        .ok_or_else(|| io::Error::other("missing payload hash"))?;
    let size = p["bytes"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing payload length"))?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || size > MAX_PAYLOAD_BYTES
    {
        return Err(io::Error::other("invalid rollout payload reference"));
    }
    let plain = directory.join(format!("{hash}.json"));
    if let Some(blocks) = replay_chunks::manifest(p)?
        && matches!(std::fs::symlink_metadata(&plain),Err(e) if e.kind()==io::ErrorKind::NotFound)
    {
        return Ok(blocks
            .into_iter()
            .map(|(h, n, _)| {
                (
                    directory.join(format!("{h}.{}", replay_chunks::SUFFIX)),
                    n as u64,
                )
            })
            .collect());
    }
    Ok(vec![(plain, size)])
}

fn versions(directory: &Path, p: &serde_json::Value) -> io::Result<Vec<PayloadDependencyVersion>> {
    let selected = objects(directory, p)?;
    let mut out = Vec::new();
    if selected[0]
        .0
        .extension()
        .is_some_and(|e| e == replay_chunks::SUFFIX)
    {
        let h = p["sha256"].as_str().expect("validated hash");
        out.push(PayloadDependencyVersion {
            path: directory.join(format!("{h}.json")),
            stamp: DependencyStamp::Missing,
            absent_selector: true,
        });
    }
    out.extend(
        selected
            .into_iter()
            .map(|(path, _)| PayloadDependencyVersion {
                stamp: dependency_stamp(&path),
                path,
                absent_selector: false,
            }),
    );
    Ok(out)
}

pub(crate) fn named_payload_version(path: &Path, line: &str) -> Vec<PayloadDependencyVersion> {
    let Ok(r) = serde_json::from_str::<serde_json::Value>(line) else {
        return vec![];
    };
    if r["type"] != KIND {
        return vec![];
    }
    versions(&root(path), &r["payload"]).unwrap_or_default()
}

enum DependencyLine<'a> {
    End,
    Ignored,
    Candidate(&'a str),
}

// A candidate can contain up to INLINE_BYTES - 1 content bytes and a CRLF.
const DEPENDENCY_LINE_LOOKAHEAD: usize = INLINE_BYTES + 1;

fn read_dependency_line<'a>(
    reader: &mut impl BufRead,
    line: &'a mut Vec<u8>,
    strict_utf8: bool,
) -> io::Result<DependencyLine<'a>> {
    line.clear();
    if reader
        .by_ref()
        .take(DEPENDENCY_LINE_LOOKAHEAD as u64)
        .read_until(b'\n', line)?
        == 0
    {
        return Ok(DependencyLine::End);
    }
    if line.len() == DEPENDENCY_LINE_LOOKAHEAD && line.last() != Some(&b'\n') {
        if strict_utf8 {
            validate_oversized_dependency_line(reader, line)?;
        } else {
            reader.skip_until(b'\n')?;
        }
        return Ok(DependencyLine::Ignored);
    }
    let content = match line.strip_suffix(b"\n") {
        Some(content) => content.strip_suffix(b"\r").unwrap_or(content),
        None => line.as_slice(),
    };
    match std::str::from_utf8(content) {
        Ok(text) if may_be_reference(text) => Ok(DependencyLine::Candidate(text)),
        Err(_) if strict_utf8 => Err(invalid_dependency_utf8()),
        _ => Ok(DependencyLine::Ignored),
    }
}

fn invalid_dependency_utf8() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "stream did not contain valid UTF-8")
}

fn validate_oversized_dependency_line(
    reader: &mut impl BufRead,
    chunk: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let terminated = chunk.last() == Some(&b'\n');
        let complete = terminated || chunk.len() < DEPENDENCY_LINE_LOOKAHEAD;
        let carry = match std::str::from_utf8(chunk) {
            Ok(_) if complete => return Ok(()),
            Ok(_) => 0,
            Err(error) if !complete && error.error_len().is_none() => {
                // Keep only a split UTF-8 code point across bounded reads.
                let start = error.valid_up_to();
                chunk.copy_within(start.., 0);
                chunk.len() - start
            }
            Err(_) => {
                // As with read_line, an I/O error later in this same line
                // takes precedence over invalid UTF-8.
                if !complete {
                    reader.skip_until(b'\n')?;
                }
                return Err(invalid_dependency_utf8());
            }
        };
        chunk.truncate(carry);
        reader
            .by_ref()
            .take((DEPENDENCY_LINE_LOOKAHEAD - carry) as u64)
            .read_until(b'\n', chunk)?;
    }
}

/// Cold-cache reference discovery only; verification remains in the canonical
/// hydrator. Warm pages stat these dependencies without replaying history.
pub async fn payload_dependency_versions(path: &Path) -> io::Result<Vec<PayloadDependencyVersion>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (physical, file) = crate::compression::open_rollout_file_with_retry(&path)?;
        let input: Box<dyn Read> = if physical
            .extension()
            .is_some_and(|extension| extension == "zst")
        {
            Box::new(zstd::stream::read::Decoder::new(file)?)
        } else {
            Box::new(file)
        };
        let mut reader = std::io::BufReader::new(input);
        let mut paths = BTreeMap::new();
        let mut line = Vec::new();
        loop {
            let text = match read_dependency_line(&mut reader, &mut line, true)? {
                DependencyLine::End => break,
                DependencyLine::Ignored => continue,
                DependencyLine::Candidate(text) => text,
            };
            let record: serde_json::Value =
                serde_json::from_str(text).map_err(io::Error::other)?;
            if record["type"] != KIND {
                continue;
            }
            for version in versions(&root(&path), &record["payload"])? {
                paths.entry(version.path.clone()).or_insert(version);
            }
        }
        Ok(paths.into_values().collect())
    })
    .await
    .map_err(io::Error::other)?
}

pub async fn payload_dependencies_unchanged(versions: &[PayloadDependencyVersion]) -> bool {
    let versions = versions.to_vec();
    tokio::task::spawn_blocking(move || {
        versions.iter().all(|version| {
            (matches!(version.stamp, DependencyStamp::Present(_)) || version.absent_selector)
                && version_matches(version)
        })
    })
    .await
    .unwrap_or(false)
}

/// Stamps every payload a rollout names, so a known payload gap can be reused.
/// Unlike [`payload_dependency_versions`], records that cannot name a payload
/// are skipped instead of failing the scan: no artifact change repairs them.
pub async fn named_payload_versions(path: &Path) -> io::Result<Vec<PayloadDependencyVersion>> {
    scan_named_payload_versions(path, None).await
}

pub(crate) async fn named_payload_versions_for_backfill(
    path: &Path,
    stop: crate::metadata::BackfillReadStop,
) -> io::Result<Vec<PayloadDependencyVersion>> {
    scan_named_payload_versions(path, Some(stop)).await
}

async fn scan_named_payload_versions(
    path: &Path,
    stop: Option<crate::metadata::BackfillReadStop>,
) -> io::Result<Vec<PayloadDependencyVersion>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use crate::metadata::BackfillReader;
        let stop = stop.as_ref();
        if let Some(stop) = stop {
            stop.check()?;
        }
        let (physical, file) = crate::compression::open_rollout_file_with_retry(&path)?;
        let file = BackfillReader(file, stop);
        let input: Box<dyn Read + '_> = if physical
            .extension()
            .is_some_and(|extension| extension == "zst")
        {
            Box::new(zstd::stream::read::Decoder::new(file)?)
        } else {
            Box::new(file)
        };
        let mut reader = std::io::BufReader::new(BackfillReader(input, stop));
        let mut paths = BTreeMap::new();
        let mut line = Vec::new();
        loop {
            if let Some(stop) = stop {
                stop.check()?;
            }
            let text = match read_dependency_line(&mut reader, &mut line, false)? {
                DependencyLine::End => break,
                DependencyLine::Ignored => continue,
                DependencyLine::Candidate(text) => text,
            };
            let Ok(record) = serde_json::from_str::<serde_json::Value>(text) else {
                continue;
            };
            if record["type"] != KIND {
                continue;
            }
            for version in versions(&root(&path), &record["payload"]).unwrap_or_default() {
                paths.entry(version.path.clone()).or_insert(version);
            }
        }
        Ok(paths.into_values().collect())
    })
    .await
    .map_err(io::Error::other)?
}

/// Unlike [`payload_dependencies_unchanged`], a payload that was missing still
/// matches while it stays missing: a known gap is read again only once a named
/// payload appears, is replaced, or is repaired.
pub async fn payload_versions_match(versions: &[PayloadDependencyVersion]) -> bool {
    let versions = versions.to_vec();
    tokio::task::spawn_blocking(move || versions.iter().all(version_matches))
        .await
        .unwrap_or(false)
}

fn version_matches(version: &PayloadDependencyVersion) -> bool {
    if version.absent_selector {
        return matches!(std::fs::symlink_metadata(&version.path), Err(e) if e.kind()==io::ErrorKind::NotFound);
    }
    !matches!(version.stamp, DependencyStamp::Unknown)
        && dependency_stamp(&version.path) == version.stamp
}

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
struct PayloadBodyVersion {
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

    fn from_file(file: &std::fs::File) -> Option<Self> {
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
            (id != [0; 16] && basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0).then(|| {
                Self {
                    identity: (identity.VolumeSerialNumber, id),
                    version: (
                        metadata.len(),
                        basic.CreationTime,
                        basic.LastWriteTime,
                        basic.ChangeTime,
                    ),
                }
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = file;
            None
        }
    }

    fn at_path(path: &Path) -> Option<Self> {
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
pub(crate) async fn sync_payload_artifacts(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let directory = root(path);
    let rollout = crate::compression::plain_rollout_path(path);
    tokio::task::spawn_blocking(move || {
        let payloads = pending_sync()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&rollout)
            .map(|state| Arc::clone(&state.payloads));
        let Some(payloads) = payloads else {
            return Ok(());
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
            return Ok(());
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
        Ok(())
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




pub(crate) fn root(path: &Path) -> PathBuf {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.file_name().is_some_and(|name| {
            name == crate::SESSIONS_SUBDIR || name == crate::ARCHIVED_SESSIONS_SUBDIR
        }) {
            return ancestor
                .parent()
                .unwrap_or(ancestor)
                .join(PAYLOAD_DIRECTORY);
        }
    }
    path.parent()
        .unwrap_or(Path::new("."))
        .join(PAYLOAD_DIRECTORY)
}

/// Held from opening an append owner through its last reference publication.
/// Ordering: retention, physical append/compression lock, append transaction.
pub(crate) fn lock_publication(path: &Path) -> io::Result<std::fs::File> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".retention.lock"))?;
    match file.try_lock_shared() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Do not leave a foreground writer behind a multi-GiB inventory.
            let _ = std::fs::File::create_new(directory.join(".retention-yield"));
            file.lock_shared()?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(file)
}

/// Collection is deferred until every authoritative rollout root and publisher
/// participates in retention ownership. Explicit resume paths can live outside
/// the session directories, and older writers do not take the retention lock.
/// Neither a bounded directory scan nor an age cutoff proves a blob is unused.
/// Without explicit home-authoritative cutover, blobs are retained by design. Only
/// abandoned private stage files are reclaimed; returns how many were removed.
pub async fn reclaim_payload_artifacts(home: &Path) -> io::Result<usize> {
    let directory = home.join("rollout-payloads");
    tokio::task::spawn_blocking(move || {
        reclaim_abandoned_payload_stages(&directory, std::time::SystemTime::now())
    })
    .await
    .map_err(io::Error::other)?
}

const PAYLOAD_STAGE_PREFIX: &str = "payload-stage-v1-";
const PAYLOAD_STAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

fn payload_stage(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix(PAYLOAD_STAGE_PREFIX)
        .suffix(".pending")
        .tempfile_in(directory)?;
    // Admission precedes the first retained byte. Normal Drop still owns error
    // cleanup; after process death this recognizable, unlocked stage is collectible.
    file.as_file().try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn reclaim_abandoned_payload_stages(
    directory: &Path,
    now: std::time::SystemTime,
) -> io::Result<usize> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tag) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PAYLOAD_STAGE_PREFIX))
            .and_then(|name| name.strip_suffix(".pending"))
        else {
            continue;
        };
        if tag.is_empty() || !tag.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        match reclaim_payload_stage(&entry.path(), now) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            // The publisher or another sweeper can settle this name after
            // enumeration, including before either metadata read or the open.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

fn reclaim_payload_stage(path: &Path, now: std::time::SystemTime) -> io::Result<bool> {
    let old_enough = |modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= PAYLOAD_STAGE_GRACE)
    };
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || !old_enough(metadata.modified()?) {
        return Ok(false);
    }
    let owner = std::fs::File::options().read(true).write(true).open(path)?;
    match owner.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    // Recheck after admission; never remove a fresh/replaced pathname based
    // on the inventory's age. Final CAS objects and legacy anonymous names
    // are deliberately outside this private staging contract.
    let current = std::fs::symlink_metadata(path)?;
    let held = owner.metadata()?;
    if !current.is_file()
        || current.len() != held.len()
        || current.modified()? != held.modified()?
        || current.created().ok() != held.created().ok()
        || !old_enough(current.modified()?)
    {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Decide from the canonical item before serializing or scheduling filesystem work.
pub(crate) fn is_artifact_candidate(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::SessionMeta(_) | RolloutItem::ToolManifest(_) => true,
        RolloutItem::SamplingBoundary(boundary) => boundary.timing_checkpoint.is_some(),
        RolloutItem::ContextReplay { .. } => true,
        RolloutItem::TurnContext(_) => is_large_validation_context(item),
        RolloutItem::EventMsg(event) => is_large_turn_diff(item) || matches!(
            event,
            EventMsg::PatchApplyEnd(_) | EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)
        ),
        _ => false,
    }
}


/// Keep ordinary diffs inline. Only large bodies warrant an independent durable
/// object so history metadata scans can skip the bytes. JSON cannot shrink the
/// UTF-8 string, so this decision needs no serialization pass.
pub(crate) fn is_large_turn_diff(item: &RolloutItem) -> bool {
    const MIN_DIFF_BYTES: usize = 256 * 1024;
    matches!(item, RolloutItem::EventMsg(EventMsg::TurnDiff(event))
        if event.unified_diff.len() >= MIN_DIFF_BYTES)
}

/// Only validation-input snapshots make these records large enough for chunking
/// to pay off. Use their unescaped size as a cheap lower bound.
pub(crate) fn is_large_validation_context(item: &RolloutItem) -> bool {
    const MIN_CHECKPOINT_BYTES: usize = 128 * 1024;
    matches!(item, RolloutItem::TurnContext(context)
        if context.validation_attempts.iter().fold(0usize, |sum, (selection, revision)| {
            sum.saturating_add(selection.len()).saturating_add(revision.len())
        }) >= MIN_CHECKPOINT_BYTES)
}

/// Artifacts are content-addressed and atomically published before the referencing line.
/// Each new body is synced before its rename; the durable rollout barrier syncs names.
/// Failures and oversized bodies fall back to the original inline record at the writer boundary.
/// The caller selects eligible items and checks the complete JSONL byte threshold.
pub(crate) fn store_value(
    path: &Path,
    mut item: serde_json::Value,
) -> io::Result<Option<Vec<u8>>> {
    // Full tool-manifest definitions are usually byte-identical across threads,
    // so the content address stores one copy for every rollout that uses them.
    let fields = item
        .as_object_mut()
        .ok_or_else(|| io::Error::other("invalid rollout object"))?;
    let timestamp = fields.remove("timestamp");
    let format_version = fields.remove("format_version");
    let chunked_kind = match item["type"].as_str() {
        Some("context_replay") => Some("context_replay"),
        Some("turn_context") => Some("turn_context"),
        Some("event_msg") if matches!(
            item["payload"]["type"].as_str(),
            Some("patch_apply_end" | "turn_diff")
        ) => Some("event_msg"),
        _ => None,
    };
    if let Some(kind) = chunked_kind {
        return replay_chunks::store(
            path,
            &item,
            kind,
            timestamp.unwrap_or_default(),
            format_version.unwrap_or_default(),
        );
    }
    let bytes = serde_json::to_vec(&item)?;
    if bytes.len() as u64 > MAX_PAYLOAD_BYTES {
        return Ok(None);
    }
    let sha256 = digest(&bytes);
    // Preserve the existing fast path: a verified object needs no new stage.
    publish_payload(path, &sha256, bytes.len() as u64, || {
        let mut temporary = payload_stage(&root(path))?;
        temporary.write_all(&bytes)?;
        Ok(temporary)
    })?;
    payload_reference(
        sha256,
        bytes.len() as u64,
        item["type"].clone(),
        timestamp,
        format_version,
    )
    .map(Some)
}

/// Validate before accepting any prefix of a bulk append. This counts without
/// allocating a serialized copy or publishing an artifact.
pub(crate) fn validate_replay_size(item: &RolloutItem) -> io::Result<()> {
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            if self.0 > MAX_PAYLOAD_BYTES {
                return Err(io::Error::other("rollout payload exceeds 256 MiB size limit"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Counter(0), item).map_err(io::Error::other)
}

/// Stream a replay or a large timing event, patch observation or turn diff into
/// the existing artifact store without first building a JSON value tree.
pub(crate) fn store_replay(
    path: &Path,
    item: &RolloutItem,
    timestamp: String,
    format_version: u32,
) -> io::Result<Vec<u8>> {
    let chunked_kind = match item {
        RolloutItem::ContextReplay { .. } => Some("context_replay"),
        RolloutItem::TurnContext(_) => Some("turn_context"),
        RolloutItem::EventMsg(EventMsg::PatchApplyEnd(_) | EventMsg::TurnDiff(_)) => {
            Some("event_msg")
        }
        _ => None,
    };
    if let Some(kind) = chunked_kind {
        let stored = if let Some(compact) = replay_wire_splice::compact(item) {
            replay_chunks::store(path, &compact, kind, timestamp.into(), format_version.into())
        } else {
            replay_chunks::store(path, item, kind, timestamp.into(), format_version.into())
        };
        return stored?.ok_or_else(|| io::Error::other("spooled record exceeds rollout payload size limit"));
    }
    let item_type = match item {
        RolloutItem::EventMsg(event) if is_spooled_event(event) => "event_msg",
        _ => return Err(io::Error::other("unsupported spooled rollout payload")),
    };
    store_serialized(
        path,
        item,
        serde_json::json!(item_type),
        Some(timestamp.into()),
        Some(format_version.into()),
    )?
    .ok_or_else(|| io::Error::other("spooled record exceeds rollout payload size limit"))
}

/// Append preflight for one well-formed current context replay reference: the body
/// must exist at its recorded size, then it is enrolled for the durable barrier.
/// It is not read, hashed or parsed; append visitors never consume replay bodies,
/// and full diagnostic readers still hydrate and verify them.
pub(crate) fn enroll_replay_reference(path: &Path, line: &str) -> io::Result<()> {
    let record: serde_json::Value = serde_json::from_str(line)?;
    for (object, bytes) in objects(&root(path), &record["payload"])? {
        let meta = std::fs::symlink_metadata(&object)?;
        if !meta.file_type().is_file() || meta.len() != bytes {
            return Err(io::Error::other(
                "rollout payload is missing, replaced, or incomplete",
            ));
        }
        enroll_payload_path_for_sync(path, object);
    }
    Ok(())
}

/// A terminal profile is bounded by rows, not bytes. An aggregate diff can
/// span multiple patch calls. Both can outgrow queue admission while still
/// fitting in the payload store.
fn is_spooled_event(event: &EventMsg) -> bool {
    matches!(
        event,
        EventMsg::TurnComplete(_)
            | EventMsg::TurnAborted(_)
            | EventMsg::PatchApplyEnd(_)
            | EventMsg::TurnDiff(_)
    )
}

/// Records whose complete body may exceed the pending queue's byte budget.
pub(crate) fn is_spooled_before_admission(item: &RolloutItem) -> bool {
    matches!(item, RolloutItem::ContextReplay { .. } | RolloutItem::TurnContext(_))
        || matches!(item, RolloutItem::EventMsg(event) if is_spooled_event(event))
}

struct PayloadWriter<W> {
    writer: W,
    bytes: u64,
    hasher: Sha256,
    limit_reached: bool,
}

impl<W: Write> PayloadWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            bytes: 0,
            hasher: Sha256::new(),
            limit_reached: false,
        }
    }
}

impl<W: Write> Write for PayloadWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(bytes.len() as u64) > MAX_PAYLOAD_BYTES {
            self.limit_reached = true;
            return Err(io::Error::other("rollout payload exceeds 256 MiB size limit"));
        }
        let written = self.writer.write(bytes)?;
        self.bytes += written as u64;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn store_serialized(
    path: &Path,
    item: &impl serde::Serialize,
    item_type: serde_json::Value,
    timestamp: Option<serde_json::Value>,
    format_version: Option<serde_json::Value>,
) -> io::Result<Option<Vec<u8>>> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let mut temporary = payload_stage(&directory)?;
    let mut writer = PayloadWriter::new(io::BufWriter::new(temporary.as_file_mut()));
    let serialized = serde_json::to_writer(&mut writer, item);
    if writer.limit_reached {
        return Ok(None);
    }
    serialized?;
    writer.flush()?;
    let bytes = writer.bytes;
    let sha256 = hex::encode(writer.hasher.clone().finalize());
    drop(writer);
    publish_payload(path, &sha256, bytes, || Ok(temporary))?;
    payload_reference(sha256, bytes, item_type, timestamp, format_version).map(Some)
}

fn publish_payload(
    path: &Path,
    sha256: &str,
    bytes: u64,
    stage: impl FnOnce() -> io::Result<tempfile::NamedTempFile>,
) -> io::Result<()> {
    publish_object(path, sha256, bytes, "json", stage)
}

fn publish_object(
    path: &Path,
    sha256: &str,
    bytes: u64,
    suffix: &str,
    stage: impl FnOnce() -> io::Result<tempfile::NamedTempFile>,
) -> io::Result<()> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let destination = directory.join(format!("{sha256}.{suffix}"));
    let verify = || verify_object(&destination, bytes, sha256);
    // The caller writes the referencing rollout line as soon as this returns,
    // and the OS may persist that line before the next durable barrier. Sync
    // the staged body before its atomic rename so a content address never
    // names bytes a crash can lose (a referenced body read back with a NUL
    // tail after power loss). The barrier still syncs names and reused objects.
    let stage = || {
        let staged = stage()?;
        staged.as_file().sync_all()?;
        Ok::<_, io::Error>(staged)
    };
    let pre_synced = if destination.exists() {
        if verify().is_err() {
            stage()?
                .persist(&destination)
                .map_err(|error| error.error)?;
        }
        None
    } else {
        match stage()?.persist_noclobber(&destination) {
            // Capture the version of the exact synced handle after publication,
            // not a new path lookup which could observe a replacement.
            Ok(file) => PayloadBodyVersion::from_file(&file),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                if verify().is_err() {
                    error
                        .file
                        .persist(&destination)
                        .map_err(|error| error.error)?;
                }
                None
            }
            Err(error) => return Err(error.error),
        }
    };
    // A preexisting object or a concurrent writer that won admission is
    // verified: never reference a partial, corrupted, or substituted object,
    // including a preexisting symlink. Reused and repaired names still take
    // the full barrier path.
    enroll_payload_for_sync(path, destination, pre_synced);
    Ok(())
}

fn payload_reference(
    sha256: String,
    bytes: u64,
    item_type: serde_json::Value,
    timestamp: Option<serde_json::Value>,
    format_version: Option<serde_json::Value>,
) -> io::Result<Vec<u8>> {
    let mut reference = serde_json::json!({
        "timestamp": timestamp, "format_version": format_version,
        "type": KIND, "payload": {"sha256": sha256, "bytes": bytes}
    });
    reference["payload"]["item_type"] = item_type;
    let mut serialized = serde_json::to_vec(&reference)?;
    serialized.push(b'\n');
    Ok(serialized)
}

/// Per-append aggregate only; blocking hydrators return their local contribution.
#[derive(Default)]
pub(crate) struct AppendPayloadTiming {
    pub(crate) candidates: usize,
    pub(crate) bytes_read: u64,
    pub(crate) read: Duration,
    pub(crate) sha256: Duration,
    pub(crate) parse: Duration,
    pub(crate) plain_replay_projected: usize,
    /// Current-format replay references enrolled after a presence/size check only.
    pub(crate) replay_size_checked: usize,
    pub(crate) enroll: Duration,
    pub(crate) envelope: Duration,
}

impl AppendPayloadTiming {
    pub(crate) fn add(&mut self, other: Self) {
        self.candidates += other.candidates;
        self.bytes_read += other.bytes_read;
        self.read += other.read;
        self.sha256 += other.sha256;
        self.parse += other.parse;
        self.plain_replay_projected += other.plain_replay_projected;
        self.replay_size_checked += other.replay_size_checked;
        self.enroll += other.enroll;
        self.envelope += other.envelope;
    }
}

pub(crate) fn time_append_stage<T>(elapsed: Option<&mut Duration>, run: impl FnOnce() -> T) -> T {
    if let Some(elapsed) = elapsed {
        let start = Instant::now();
        let result = run();
        *elapsed += start.elapsed();
        result
    } else {
        run()
    }
}

fn read_payload(
    directory: &Path,
    sha256: &str,
    bytes: u64,
    mut timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<Vec<u8>> {
    if sha256.len() != 64
        || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || bytes > MAX_PAYLOAD_BYTES
    {
        return Err(io::Error::other("invalid rollout payload reference"));
    }
    let payload = time_append_stage(timing.as_mut().map(|t| &mut t.read), || {
        read_payload_bytes(directory, sha256, bytes)
    })?;
    if let Some(timing) = timing.as_mut() {
        timing.bytes_read += payload.len() as u64;
    }
    if payload.len() as u64 != bytes
        || time_append_stage(timing.map(|t| &mut t.sha256), || digest(&payload)) != sha256
    {
        return Err(io::Error::other("rollout payload checksum mismatch"));
    }
    Ok(payload)
}

fn read_payload_bytes(directory: &Path, sha256: &str, bytes: u64) -> io::Result<Vec<u8>> {
    let path = directory.join(format!("{sha256}.json"));
    read_object(&path, bytes)
}

fn verify_object(path: &Path, bytes: u64, expected: &str) -> io::Result<()> {
    let mut file = open_payload_object(path, bytes)?.take(bytes.saturating_add(1));
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut read = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        read += count as u64;
        hasher.update(&buffer[..count]);
    }
    if read != bytes || hex::encode(hasher.finalize()) != expected {
        return Err(io::Error::other("rollout payload checksum mismatch"));
    }
    Ok(())
}

fn open_payload_object(path: &Path, bytes: u64) -> io::Result<std::fs::File> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() != bytes {
        return Err(io::Error::other(
            "rollout payload is missing, replaced, or incomplete",
        ));
    }
    let (file, opened) = codex_file_system::open_regular_file_for_read(path)?;
    if opened.len() != bytes {
        return Err(io::Error::other(
            "rollout payload is missing, replaced, or incomplete",
        ));
    }
    Ok(file)
}

fn read_object(path: &Path, bytes: u64) -> io::Result<Vec<u8>> {
    let mut payload = Vec::new();
    open_payload_object(path, bytes)?
        .take(bytes.saturating_add(1))
        .read_to_end(&mut payload)?;
    Ok(payload)
}

pub(crate) fn hydrate_line(path: &Path, line: String) -> io::Result<String> {
    hydrate_line_with_limit(path, line, false, u64::MAX)
}

pub(crate) enum HydratedRecord {
    Text(String),
    Parsed(serde_json::Value),
}

pub(crate) fn hydrate_record(
    path: &Path,
    line: String,
    enroll: bool,
    decode_value: bool,
    timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<HydratedRecord> {
    hydrate_record_with_limit(path, line, enroll, decode_value, u64::MAX, timing)
}

pub(crate) fn hydrate_line_bounded(
    path: &Path,
    line: String,
    max_bytes: u64,
) -> io::Result<String> {
    hydrate_line_with_limit(path, line, false, max_bytes)
}

fn hydrate_line_with_limit(
    path: &Path,
    line: String,
    enroll: bool,
    max_bytes: u64,
) -> io::Result<String> {
    match hydrate_record_with_limit(path, line, enroll, false, max_bytes, None)? {
        HydratedRecord::Text(line) => Ok(line),
        HydratedRecord::Parsed(_) => unreachable!("text-only hydration"),
    }
}

fn hydrate_record_with_limit(
    path: &Path,
    line: String,
    enroll: bool,
    decode_value: bool,
    max_bytes: u64,
    mut timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<HydratedRecord> {
    if !may_be_reference(&line) {
        return Ok(HydratedRecord::Text(line));
    }
    if let Some(timing) = timing.as_mut() {
        timing.candidates += 1;
    }
    let mut reference: serde_json::Value = match time_append_stage(
        timing.as_mut().map(|t| &mut t.parse),
        || serde_json::from_str(&line),
    ) {
        Ok(value) => value,
        Err(_) => return Ok(HydratedRecord::Text(line)), // Preserve torn-line handling.
    };
    if reference["type"] != KIND {
        return Ok(HydratedRecord::Text(line));
    }
    if reference["format_version"].as_u64()
        == Some(u64::from(codex_protocol::protocol::TYPED_ROLLOUT_FORMAT_VERSION))
        && !is_detached_session_meta_marker(&reference)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "version 2 permits only a session_meta reference as a detached marker",
        ));
    }
    let sha256 = reference["payload"]["sha256"]
        .as_str()
        .ok_or_else(|| io::Error::other("rollout payload has no hash"))?;
    let bytes = reference["payload"]["bytes"]
        .as_u64()
        .ok_or_else(|| io::Error::other("rollout payload has no byte length"))?;
    if bytes > max_bytes {
        return Err(io::Error::other(format!(
            "rollout payload exceeds the remaining {max_bytes}-byte export budget"
        )));
    }
    // Keep large nested bodies as borrowed JSON. Materializing a diagnostic
    // snapshot here only to serialize it for the canonical decoder duplicates
    // its entire object tree on every history read and cold resume.
    let directory = root(path);
    let objects = objects(&directory, &reference["payload"])?;
    let payload = if objects[0]
        .0
        .extension()
        .is_some_and(|e| e == replay_chunks::SUFFIX)
    {
        let blocks =
            replay_chunks::manifest(&reference["payload"])?.expect("selected chunk representation");
        let data = time_append_stage(timing.as_deref_mut().map(|t| &mut t.read), || {
            replay_chunks::read(&directory, &blocks, bytes)
        })?;
        if let Some(t) = timing.as_deref_mut() {
            t.bytes_read += data.len() as u64;
        }
        if time_append_stage(timing.as_deref_mut().map(|t| &mut t.sha256), || {
            digest(&data)
        }) != sha256
        {
            return Err(io::Error::other("rollout payload checksum mismatch"));
        }
        data
    } else {
        read_payload(&directory, sha256, bytes, timing.as_deref_mut())?
    };
    if !enroll && reference["payload"]["item_type"] == "context_replay"
        && payload.windows(replay_wire_splice::KEY.len()).any(|window| window == replay_wire_splice::KEY.as_bytes())
    {
        let mut item: serde_json::Value = serde_json::from_slice(&payload)?;
        if item.pointer("/payload/capture/transport_request_splice_v1").is_some() {
            check_payload_type(&item["type"], &reference["payload"]["item_type"])?;
            replay_wire_splice::expand(&mut item)?;
            item["timestamp"] = reference["timestamp"].take();
            item["format_version"] = reference["format_version"].take();
            if decode_value {
                return Ok(HydratedRecord::Parsed(item));
            }
            let line = serde_json::to_string(&item)?;
            if line.len() as u64 > max_bytes {
                return Err(io::Error::other(format!(
                    "hydrated rollout payload exceeds the remaining {max_bytes}-byte export budget"
                )));
            }
            return Ok(HydratedRecord::Text(line));
        }
    }
    let mut projected_plain_replay = false;
    let append_value = decode_value.then(|| {
        time_append_stage(timing.as_mut().map(|t| &mut t.parse), || {
            if enroll
                && reference["payload"]["item_type"].as_str() == Some("context_replay")
                && let Some(projected) = plain_replay::try_project(&line, &payload)
            {
                projected_plain_replay = true;
                return Ok(projected);
            }
            serde_json::from_slice(&payload)
        })
    });
    if let Some(timing) = timing.as_mut() {
        timing.plain_replay_projected += usize::from(projected_plain_replay);
    }
    if let Some(Ok(serde_json::Value::Object(mut item))) = append_value
        && item.len() == 2
        && item.contains_key("payload")
        && item.contains_key("type")
    {
        let item_type = item.get("type").unwrap_or(&serde_json::Value::Null);
        check_payload_type(item_type, &reference["payload"]["item_type"])?;
        if enroll {
            time_append_stage(timing.as_mut().map(|t| &mut t.enroll), || {
                for (object, _) in &objects {
                    enroll_payload_path_for_sync(path, object.clone());
                }
            });
        }
        // Same precedence as text hydration: record metadata belongs to
        // the reference, which can share one body across multiple records.
        return time_append_stage(timing.map(|t| &mut t.envelope), || {
            item.insert("timestamp".to_owned(), reference["timestamp"].take());
            item.insert("format_version".to_owned(), reference["format_version"].take());
            Ok(HydratedRecord::Parsed(serde_json::Value::Object(item)))
        });
    }
    // For noncanonical bodies keep text hydration's normalization and error
    // classification (including serde_json's reserved first-key handling).
    let (item, item_type) =
        time_append_stage(timing.as_mut().map(|t| &mut t.parse), || {
            let item: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_slice(&payload)?;
            let item_type: serde_json::Value = item
                .get("type")
                .map(|value| serde_json::from_str(value.get()))
                .transpose()?
                .unwrap_or(serde_json::Value::Null);
            Ok::<_, io::Error>((item, item_type))
        })?;
    check_payload_type(&item_type, &reference["payload"]["item_type"])?;
    if enroll {
        time_append_stage(timing.as_mut().map(|t| &mut t.enroll), || {
            for (object, _) in &objects {
                enroll_payload_path_for_sync(path, object.clone());
            }
        });
    }
    time_append_stage(timing.map(|t| &mut t.envelope), move || {
        let mut item = item;
        let timestamp = serde_json::value::to_raw_value(&reference["timestamp"])?;
        let format_version = serde_json::value::to_raw_value(&reference["format_version"])?;
        item.insert("timestamp".to_owned(), &timestamp);
        item.insert("format_version".to_owned(), &format_version);
        serde_json::to_string(&item)
            .map(HydratedRecord::Text)
            .map_err(io::Error::other)
    })
}

fn check_payload_type(
    item_type: &serde_json::Value,
    expected: &serde_json::Value,
) -> io::Result<()> {
    if item_type != expected || item_type == KIND {
        return Err(io::Error::other("rollout payload type mismatch"));
    }
    Ok(())
}

fn enroll_payload_path_for_sync(path: &Path, destination: PathBuf) {
    enroll_payload_for_sync(path, destination, None);
}

fn enroll_payload_for_sync(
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
