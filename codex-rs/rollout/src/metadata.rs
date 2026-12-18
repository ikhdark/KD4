use crate::ARCHIVED_SESSIONS_SUBDIR;
use crate::SESSIONS_SUBDIR;
use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;
use crate::payload_artifact::PayloadDependencyVersion;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionSource;
use codex_state::ExtractionOutcome;
use codex_state::ThreadMetadataBuilder;
use codex_state::ThreadMetadataRolloutReducer;
use codex_utils_absolute_path::normalize_for_native_workdir;
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use tracing::warn;

mod backfill;
mod scan;

pub(crate) use backfill::backfill_sessions_until;
pub use scan::builder_from_items;
pub(crate) use scan::builder_from_session_meta;
pub(crate) use scan::extract_metadata_from_rollout;
use scan::extract_metadata_inner;
pub use scan::has_unavailable_session_meta;

const LOG_TARGET: &str = module_path!();

/// The lease normally outlives a bounded pass. Keep it live while that pass owns
/// the claim, even when a slow operation has not yielded to the pass deadline.
pub(crate) const BACKFILL_LEASE_SECONDS: i64 = 30;

/// A running blocking scan cannot be cancelled by dropping its join handle.
#[derive(Clone)]
pub(crate) struct BackfillReadStop {
    runtime: Option<codex_state::StateRuntime>,
    abandoned: Arc<AtomicBool>,
    speculative_cancel: Option<Arc<AtomicBool>>,
}

impl BackfillReadStop {
    pub(crate) fn for_request() -> (Self, BackfillReadScope) {
        let stop = Self {
            runtime: None,
            abandoned: Arc::new(AtomicBool::new(false)),
            speculative_cancel: None,
        };
        (stop.clone(), BackfillReadScope(stop))
    }

    fn requested(&self) -> bool {
        self.abandoned.load(Ordering::Relaxed)
            || self.speculative_cancel.as_ref().is_some_and(|cancel| cancel.load(Ordering::Relaxed))
            || self
                .runtime
                .as_ref()
                .is_some_and(codex_state::StateRuntime::backfill_stop_requested)
    }

    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.requested() {
            // A buffered read retries Interrupted, so return a terminal error.
            return Err(std::io::Error::other("rollout projection cancelled"));
        }
        Ok(())
    }
}

pub(crate) struct BackfillReadScope(BackfillReadStop);

impl Drop for BackfillReadScope {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// Scoped to one claimed pass. A heartbeat owns no watermark and cannot
/// resurrect a released or superseded claim.
struct BackfillHeartbeat(tokio::task::JoinHandle<()>);

impl BackfillHeartbeat {
    fn start(
        runtime: codex_state::StateRuntime,
        claim: codex_state::BackfillClaim,
        lease_seconds: i64,
        stop: BackfillReadStop,
    ) -> Self {
        let cadence = std::time::Duration::from_secs(lease_seconds.max(1) as u64) / 3;
        Self(tokio::spawn(async move {
            loop {
                tokio::time::sleep(cadence).await;
                if stop.requested() {
                    return;
                }
                if let Err(error) = runtime.renew_backfill_claim(&claim).await {
                    if !stop.requested() {
                        warn!(%error, "failed to renew rollout backfill claim; abandoning the pass");
                        stop.abandon();
                    }
                    return;
                }
            }
        }))
    }
}

impl Drop for BackfillHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct BackfillReader<'a, R>(pub R, pub Option<&'a BackfillReadStop>);

impl<R: std::io::Read> std::io::Read for BackfillReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(stop) = self.1 {
            stop.check()?;
        }
        self.0.read(buf)
    }
}

pub(crate) async fn rollout_source_version(
    path: &Path,
) -> anyhow::Result<(PathBuf, u64, Option<SystemTime>)> {
    let path = crate::existing_rollout_path(path)
        .await
        .ok_or_else(|| anyhow::anyhow!("rollout is missing"))?;
    let metadata = tokio::fs::metadata(&path).await?;
    Ok((path, metadata.len(), metadata.modified().ok()))
}

/// Prepare the canonical source fence outside SQLite. After writer admission
/// the callback never waits for a rollout lock: writers already holding one
/// can finish, and a busy source is left pending.
async fn prepare_reconciliation_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
    stamp: Option<RolloutFileStamp>,
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    let (physical, length, modified) = source_version;
    let lock_path = physical.clone();
    let (representation, writer) = tokio::task::spawn_blocking(move || {
        compression::prepare_rollout_source_fence(&lock_path)
    })
    .await??;
    Ok(move || {
        representation.try_lock_shared().map_err(std::io::Error::from)?;
        writer.try_lock_shared().map_err(std::io::Error::from)?;
        let active = compression::existing_rollout_path_blocking(&physical);
        anyhow::ensure!(
            active.as_deref() == Some(physical.as_path()),
            "rollout representation changed during metadata extraction; reconciliation remains pending"
        );
        let file = File::open(&physical)?;
        let current = file.metadata()?;
        anyhow::ensure!(
            current.len() == length
                && current.modified().ok().zip(modified).is_some_and(|(a, b)| a == b)
                && stamp.as_ref().is_none_or(|expected| {
                    RolloutFileStamp::from_file(&file, &current).as_ref() == Some(expected)
                }),
            "rollout changed during metadata extraction; reconciliation remains pending"
        );
        Ok((representation, writer))
    })
}

pub(crate) async fn prepare_request_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    prepare_reconciliation_source_fence(source_version, None).await
}

/// Pre-extraction authority snapshot for a rollout. The index lookup matches
/// the stored path spelling exactly, while reconciliation compares locations
/// as paths. A row indexed under another safe spelling of this same file (such
/// as a Windows verbatim prefix) is its existing authority, not a concurrent insert.
pub(crate) async fn expected_thread_metadata_for_rollout(
    runtime: &codex_state::StateRuntime,
    rollout_path: &Path,
) -> anyhow::Result<Option<codex_state::ThreadMetadata>> {
    if let Some(metadata) = runtime
        .thread_metadata_for_rollout_path(rollout_path)
        .await?
    {
        return Ok(Some(metadata));
    }
    let plain_rollout_path = compression::plain_rollout_path(rollout_path);
    let Some((_, uuid)) = plain_rollout_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_timestamp_uuid_from_filename)
    else {
        return Ok(None);
    };
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = normalize_for_native_workdir(&plain_rollout_path);
    Ok(runtime.get_thread(thread_id).await?.filter(|metadata| {
        // Compare the logical rollout path under the platform's safe spelling
        // rules, without accepting a genuinely moved rollout.
        let plain_stored_path = compression::plain_rollout_path(&metadata.rollout_path);
        normalize_for_native_workdir(&plain_stored_path) == rollout_path
    }))
}

/// A filesystem identity in addition to the timestamps and length: a pathname,
/// mtime, and length can all survive an atomic replacement.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RolloutFileStamp {
    identity: (u64, u64),
    created: Option<SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    len: u64,
    modified: SystemTime,
}

impl RolloutFileStamp {
    fn from_file(_file: &File, metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
            use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the live file owns the handle; success initializes info.
            if unsafe { GetFileInformationByHandle(_file.as_raw_handle().cast(), info.as_mut_ptr()) }
                == 0
            {
                return None;
            }
            let info = unsafe { info.assume_init() };
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let identity = return None;
        Some(Self {
            identity,
            created: metadata.created().ok(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

#[derive(Default)]
pub(crate) struct RolloutMetadataAccumulator {
    metadata: Option<codex_state::ThreadMetadata>,
    reducer: Option<ThreadMetadataRolloutReducer>,
    has_metadata_builder: bool,
    parent_thread_id: Option<ThreadId>,
    saw_item: bool,
    saw_first_session_meta: bool,
    has_canonical_session_meta: bool,
    persisted_recency_at: bool,
}

impl RolloutMetadataAccumulator {
    /// A record classified as irrelevant still proves the rollout is not empty.
    fn note_undecoded_record(&mut self, rollout_path: &Path) {
        self.begin_projection(rollout_path);
    }

    fn begin_projection(&mut self, rollout_path: &Path) {
        self.saw_item = true;
        if self.metadata.is_none() {
            let builder = builder_from_items(&[], rollout_path);
            self.has_metadata_builder = builder.is_some();
            // A late SessionMeta may supply the identity for a nonstandard filename.
            // Until then, fold events into a provisional projection instead of
            // retaining arbitrarily many user messages and settings snapshots.
            let builder = builder.unwrap_or_else(|| {
                ThreadMetadataBuilder::new(
                    ThreadId::new(),
                    rollout_path.to_path_buf(),
                    DateTime::<Utc>::UNIX_EPOCH,
                    SessionSource::default(),
                )
            });
            self.metadata = Some(builder.build());
            self.reducer = Some(ThreadMetadataRolloutReducer::default());
        }
    }

    pub(crate) fn push(&mut self, item: RolloutItem, rollout_path: &Path) {
        self.begin_projection(rollout_path);
        if let RolloutItem::SessionMeta(meta_line) = &item
            && !self.saw_first_session_meta
        {
            self.saw_first_session_meta = true;
            if let Some(builder) = builder_from_session_meta(meta_line, rollout_path) {
                self.parent_thread_id = builder.parent_thread_id;
                let mut canonical = builder.build();
                if let Some(projected) = self.metadata.take() {
                    // Before the first SessionMeta, only these non-setting
                    // fields can change. The reducer retains settings in order.
                    canonical.title = projected.title;
                    canonical.preview = projected.preview;
                    canonical.first_user_message = projected.first_user_message;
                    canonical.tokens_used = projected.tokens_used;
                    if self.persisted_recency_at {
                        canonical.recency_at = projected.recency_at;
                    }
                }
                self.metadata = Some(canonical);
                self.has_metadata_builder = true;
                self.has_canonical_session_meta = true;
            }
        }
        if codex_state::latest_rollout_recency_at(std::slice::from_ref(&item)).is_some() {
            self.persisted_recency_at = true;
        }
        if let (Some(projected), Some(streaming_reducer)) =
            (self.metadata.as_mut(), self.reducer.as_mut())
        {
            streaming_reducer.apply_item(projected, &item);
        }
    }

    pub(crate) async fn finish(
        self,
        rollout_path: &Path,
        parse_errors: usize,
    ) -> anyhow::Result<ExtractionOutcome> {
        if !self.saw_item {
            return Err(anyhow::anyhow!(
                "empty session file: {}",
                rollout_path.display()
            ));
        }

        let mut metadata = self
            .metadata
            .filter(|_| self.has_metadata_builder)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "rollout missing metadata builder: {}",
                    rollout_path.display()
                )
            })?;
        let reducer = self.reducer.ok_or_else(|| {
            anyhow::anyhow!(
                "rollout metadata projection is missing its reducer: {}",
                rollout_path.display()
            )
        })?;
        reducer.finish(&mut metadata);
        if let Some(updated_at) = file_modified_time_utc(rollout_path).await {
            metadata.updated_at = updated_at;
            if !self.persisted_recency_at {
                metadata.recency_at = updated_at;
            }
        }
        Ok(ExtractionOutcome {
            metadata,
            parent_thread_id: self.parent_thread_id,
            has_canonical_session_meta: self.has_canonical_session_meta,
            parse_errors,
            unresolved_payloads: 0,
        })
    }
}



/// Preserve the state owner's existing optimistic preflight and additionally
/// require physical identity before reusing a result in this runtime's memo.
#[derive(Debug, Eq, PartialEq)]
struct RolloutSourceVersion {
    state_version: (PathBuf, u64, Option<SystemTime>),
    stamp: Option<RolloutFileStamp>,
}

async fn backfill_source_version(path: &Path) -> std::io::Result<RolloutSourceVersion> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (physical, file) = compression::open_rollout_file_with_retry(&path)?;
        let metadata = file.metadata()?;
        let stamp = RolloutFileStamp::from_file(&file, &metadata);
        let modified = stamp
            .as_ref()
            .map(|stamp| stamp.modified)
            .or_else(|| metadata.modified().ok());
        Ok(RolloutSourceVersion {
            state_version: (physical, metadata.len(), modified),
            stamp,
        })
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Outcomes one runtime already reconciled, keyed by discovered rollout path.
///
/// Reuse requires an unchanged physical source. A provisional or unsupported
/// result also requires its independently mutable payload dependencies to match.
#[derive(Default)]
pub(crate) struct BackfillMemo {
    entries: HashMap<PathBuf, BackfillMemoEntry>,
    last_pass: Option<PassRemainder>,
    discovery: Option<BackfillDiscovery>,
    reported_payload_gaps: usize,
}

struct BackfillDiscovery {
    home: PathBuf,
    pending: Vec<(PathBuf, bool)>,
    current: Option<(tokio::fs::ReadDir, bool)>,
    entry: Option<(tokio::fs::DirEntry, bool)>,
    paths: std::collections::BTreeMap<String, BackfillRolloutPath>,
    failed: bool,
}

/// What a pass that claimed the backfill lease left unsettled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassRemainder {
    /// Every rollout after the checkpoint settled with complete metadata coverage.
    Settled,
    /// Discovery retained a traversal cursor after a bounded slice. The caller
    /// may continue with this memo while its overall deadline permits.
    DiscoveryPending,
    /// The bounded pass stopped with work left; its checkpoint is durable.
    Stopped,
    /// A failure a retry may resolve remains.
    Unresolved,
}

struct BackfillMemoEntry {
    source: RolloutSourceVersion,
    outcome: BackfillMemoOutcome,
    observed_at: std::time::Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackfillMemoStatus {
    Settled,
    PayloadGap,
    MissingCanonicalMetadata,
    Unsupported,
}

enum BackfillMemoOutcome {
    /// Reconciled with canonical session metadata.
    Settled,
    /// The rollout cannot prove a canonical identity or parent at this revision.
    MissingCanonicalMetadata,
    /// Indexed provisionally with an unreadable session metadata payload. It cannot
    /// certify lineage or advance the checkpoint. Retry when the rollout or its
    /// payload dependencies change; `None` until a confirming read stamps them.
    PayloadGap(Option<Vec<PayloadDependencyVersion>>),
    /// Unsupported by this binary; do not advance coverage through it.
    Unsupported(Vec<PayloadDependencyVersion>),
}

impl BackfillMemo {
    /// Returns the last disposition only while its inputs still match.
    async fn reusable_outcome(
        &self,
        path: &Path,
        source: &RolloutSourceVersion,
    ) -> Option<BackfillMemoStatus> {
        source.stamp.as_ref()?;
        let entry = self.entries.get(path).filter(|entry| entry.source == *source)?;
        match &entry.outcome {
            BackfillMemoOutcome::Settled => Some(BackfillMemoStatus::Settled),
            BackfillMemoOutcome::MissingCanonicalMetadata => {
                Some(BackfillMemoStatus::MissingCanonicalMetadata)
            }
            BackfillMemoOutcome::PayloadGap(Some(dependencies)) => {
                if entry.observed_at.elapsed() >= std::time::Duration::from_secs(30) {
                    return None;
                }
                crate::payload_artifact::payload_versions_match(dependencies)
                    .await
                    .then_some(BackfillMemoStatus::PayloadGap)
            }
            BackfillMemoOutcome::PayloadGap(None) => None,
            BackfillMemoOutcome::Unsupported(dependencies) => {
                (dependencies.is_empty()
                    || crate::payload_artifact::payload_versions_match(dependencies).await)
                    .then_some(BackfillMemoStatus::Unsupported)
            }
        }
    }

    /// A gap already seen at this exact rollout version: the rollout has stopped
    /// changing, so stamping its payloads now lets the next read confirm the gap.
    fn payload_gap_at(&self, path: &Path, source: &RolloutSourceVersion) -> bool {
        source.stamp.is_some()
            && self.entries.get(path).is_some_and(|entry| {
                entry.source == *source && matches!(entry.outcome, BackfillMemoOutcome::PayloadGap(_))
            })
    }

    /// What the latest [`backfill_sessions_until`] call left unsettled; `None`
    /// when that call did not claim the lease and run a pass.
    pub(crate) fn last_pass_remainder(&self) -> Option<PassRemainder> {
        self.last_pass
    }
}

/// Work done by one backfill pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillPassReport {
    /// Rollouts whose history this pass read.
    pub(crate) extracted: usize,
    /// Rollouts whose earlier outcome was kept because nothing it read changed.
    pub(crate) unchanged: usize,
}

/// One rollout's independent read work within a backfill pass.
enum BackfillRead {
    SourceUnavailable,
    AuthorityUnavailable,
    Unchanged {
        source_version: RolloutSourceVersion,
        status: BackfillMemoStatus,
    },
    Read {
        start: Box<BackfillReadStart>,
        extraction: anyhow::Result<Box<ExtractionOutcome>>,
    },
}

/// A rollout's stamps and row snapshot, taken before its history is read.
struct BackfillReadStart {
    source_version: RolloutSourceVersion,
    gap_dependencies: Option<Vec<PayloadDependencyVersion>>,
    expected: Option<codex_state::ThreadMetadata>,
}

/// Everything a read needs from the database, awaited on the pass's own task. An in-flight read
/// advances only while the pass polls it, so one waiting on a pooled connection would keep it
/// through the pass's writes: enough of them exhaust the pool, the pass cannot write, and every
/// state DB user waits out the pool's acquire timeout.
async fn start_backfill_read(
    runtime: &codex_state::StateRuntime,
    rollout: &BackfillRolloutPath,
    memo: &BackfillMemo,
    stop: &BackfillReadStop,
) -> Result<BackfillReadStart, BackfillRead> {
    let Ok(source_version) = backfill_source_version(&rollout.path).await else {
        return Err(BackfillRead::SourceUnavailable);
    };
    let Ok(expected) = expected_thread_metadata_for_rollout(runtime, &rollout.path).await else {
        return Err(BackfillRead::AuthorityUnavailable);
    };
    if let Some(status) = memo.reusable_outcome(&rollout.path, &source_version).await
        && (status != BackfillMemoStatus::Settled || expected.is_some())
    {
        return Err(BackfillRead::Unchanged {
            source_version,
            status,
        });
    }
    // Stamp a known gap's payloads before reading it again, so a payload that
    // appears during or after this read is still a change for the next pass.
    let gap_dependencies = if memo.payload_gap_at(&rollout.path, &source_version) {
        crate::payload_artifact::named_payload_versions_for_backfill(
            &source_version.state_version.0,
            stop.clone(),
        )
        .await
        .ok()
    } else {
        None
    };
    Ok(BackfillReadStart {
        source_version,
        gap_dependencies,
        expected,
    })
}

async fn finish_backfill_read(
    start: Result<BackfillReadStart, BackfillRead>,
    rollout: &BackfillRolloutPath,
    stop: BackfillReadStop,
) -> BackfillRead {
    let start = match start {
        Ok(start) => start,
        Err(read) => return read,
    };
    let extraction = extract_metadata_inner(&rollout.path, Some(stop)).await;
    BackfillRead::Read {
        start: Box::new(start),
        extraction: extraction.map(Box::new),
    }
}

fn apply_backfill_memo_updates(
    memo: &mut BackfillMemo,
    updates: &mut Vec<(PathBuf, Option<BackfillMemoEntry>)>,
) {
    for (path, entry) in updates.drain(..) {
        match entry {
            Some(entry) => {
                memo.entries.insert(path, entry);
            }
            None => {
                memo.entries.remove(&path);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct BackfillRolloutPath {
    watermark: String,
    path: PathBuf,
    archived: bool,
    filename_id: Option<ThreadId>,
}

fn backfill_watermark_for_path(codex_home: &Path, path: &Path) -> String {
    path.strip_prefix(codex_home)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = compression::file_modified_time(path).await.ok()??;
    DateTime::<Utc>::from_timestamp(modified.unix_timestamp(), modified.nanosecond())
}

impl BackfillDiscovery {
    fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            pending: vec![(home.join(SESSIONS_SUBDIR), false), (home.join(ARCHIVED_SESSIONS_SUBDIR), true)],
            current: None,
            entry: None,
            paths: std::collections::BTreeMap::new(),
            failed: false,
        }
    }

    async fn advance(&mut self, should_stop: &mut impl FnMut() -> bool) -> bool {
        // Retain traversal and in-flight entry ownership at every await so a
        // cancelled pass cannot silently omit a directory or consumed entry.
        for _ in 0..4096 {
            if should_stop() { return false; }
            if self.entry.is_none() {
                if self.current.is_none() {
                    let Some((dir, archived)) = self.pending.last().cloned() else { return true; };
                    let opened = tokio::fs::read_dir(&dir).await;
                    self.pending.pop();
                    match opened {
                        Ok(reader) => self.current = Some((reader, archived)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            self.failed = true;
                            warn!(path = %dir.display(), %error, "rollout discovery remains incomplete");
                            continue;
                        }
                    }
                }
                let Some((reader, archived)) = self.current.as_mut() else { continue; };
                let archived = *archived;
                match reader.next_entry().await {
                    Ok(Some(entry)) => self.entry = Some((entry, archived)),
                    Ok(None) => { self.current = None; continue; }
                    Err(error) => {
                        self.failed = true;
                        self.current = None;
                        warn!(%error, "rollout directory enumeration remains incomplete");
                        continue;
                    }
                }
            }
            let Some((entry, archived)) = self.entry.as_ref() else { continue; };
            let archived = *archived;
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error) => {
                    self.failed = true;
                    warn!(path = %path.display(), %error, "rollout entry inspection remains incomplete");
                    self.entry.take();
                    continue;
                }
            };
            if file_type.is_dir() {
                self.pending.push((path, archived));
            } else if file_type.is_file()
                && let Some(rollout_file) = compression::RolloutFile::from_path_async(path).await
            {
                let filename_id = parse_timestamp_uuid_from_filename(rollout_file.plain_file_name())
                    .and_then(|(_, id)| ThreadId::from_string(&id.to_string()).ok());
                let path = rollout_file.into_path();
                let watermark = backfill_watermark_for_path(&self.home, &path);
                self.paths.insert(watermark.clone(), BackfillRolloutPath { watermark, path, archived, filename_id });
            }
            self.entry.take();
        }
        false
    }
}

