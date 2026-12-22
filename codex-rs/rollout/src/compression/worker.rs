use std::ffi::OsStr;
use std::fs::File;
use std::fs::FileTimes;
use std::fs::Permissions;
use std::io;
use std::io::Read;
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

use super::TEMP_SUFFIX;
use super::metrics;
use super::metrics::FileEvent;
use super::metrics::RunStatus;
use super::metrics::TempCleanup;
use super::path;
use super::try_lock_rollout_for_compression;

const TEMP_PREFIX: &str = "rollout-compress-";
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
            metrics::run(RunStatus::SkippedAlreadyRunning);
            debug!(
                "rollout compression worker recently ran or is already running for {}",
                codex_home.display()
            );
            return Ok(());
        }
        Err(err) => {
            metrics::run(RunStatus::Failed(None));
            return Err(err);
        }
    };

    metrics::run(RunStatus::Started);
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
            metrics::run(RunStatus::Failed(Some(window.started_at)));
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
        metrics::run(RunStatus::Stopped(window.started_at));
        // An interrupted pass must not impose the completed-pass cooldown.
        tokio::task::spawn_blocking(move || drop(marker))
            .await
            .map_err(io::Error::other)?;
    } else {
        metrics::run(RunStatus::Completed(window.started_at));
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
                // A nested history is owned by a different pool. Do not
                // rename its files while only one home's GC is fenced.
                let name = entry.file_name();
                if !name.eq_ignore_ascii_case(SESSIONS_SUBDIR)
                    && !name.eq_ignore_ascii_case(ARCHIVED_SESSIONS_SUBDIR)
                {
                    stack.push(path);
                }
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
            metrics::file(FileEvent::Scanned);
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
pub(super) enum CompressionOutcome {
    Compressed,
    SkippedNotCold,
    SkippedChanged,
    SkippedAlreadyCompressed,
    SkippedLocked,
}

impl CompressionOutcome {
    pub(super) fn tag(self) -> &'static str {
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
            metrics::file(FileEvent::Measured(
                outcome,
                duration,
                measurement.source_bytes,
                measurement.compressed_bytes,
            ));
        }
        Ok((path, duration, Err(err))) => {
            stats.failed = stats.failed.saturating_add(1);
            metrics::file(FileEvent::Failed(Some(duration)));
            warn!("failed to compress rollout {}: {err}", path.display());
        }
        Err(err) => {
            stats.failed = stats.failed.saturating_add(1);
            metrics::file(FileEvent::Failed(None));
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
    let Some(_collector) = crate::payload_artifact::try_lock_compression(path)? else {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedLocked,
            /*source_bytes*/ None,
            /*compressed_bytes*/ None,
        ));
    };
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
        .prefix(TEMP_PREFIX)
        .suffix(TEMP_SUFFIX)
        .tempfile_in(temp_dir)?;
    let mut source = super::open_regular_rollout_identity_file(path)?;
    let encoded_source_bytes = encode_zstd_to_writer(&mut source, temp_file.as_file_mut())?;
    temp_file.as_file_mut().flush()?;
    if encoded_source_bytes != before.len || !same_file_state(path, &before)? {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedChanged,
            source_bytes,
            /*compressed_bytes*/ None,
        ));
    }
    verify_zstd(temp_file.as_file_mut(), &mut source, encoded_source_bytes)?;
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
    if !same_file_state(path, &before)?
        || !super::rollout_handles_same_identity(&source, &super::open_regular_rollout_identity_file(path)?)?
    {
        super::remove_owned_rollout_file(&compressed_path, &published)?;
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedChanged,
            source_bytes,
            /*compressed_bytes*/ None,
        ));
    }
    if let Err(error) = super::remove_owned_rollout_file(path, &source) {
        // Only roll back a failed removal while this exact source remains.
        if same_file_state(path, &before)?
            && super::rollout_handles_same_identity(&source, &super::open_regular_rollout_identity_file(path)?)?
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

fn encode_zstd_to_writer(input: &mut File, output: impl Write) -> io::Result<u64> {
    let mut encoder = zstd::stream::write::Encoder::new(output, COMPRESSION_LEVEL)?;
    let source_bytes = io::copy(input, &mut encoder)?;
    encoder.finish()?;
    Ok(source_bytes)
}

fn verify_zstd(input: &mut File, source: &mut File, expected_bytes: u64) -> io::Result<()> {
    use std::io::Seek;
    input.rewind()?;
    source.rewind()?;
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    // Compare the actual handles under the compression lock. A valid frame
    // with the expected length is not proof of identical content.
    let mut decoded = io::BufReader::new(decoder.by_ref().take(expected_bytes));
    let original = io::BufReader::new(source.take(expected_bytes));
    if !super::movement::readers_have_identical_bytes(original, &mut decoded)?
        || decoded.get_ref().limit() != 0
        // Check the frame tail and any following frames without draining excess output.
        || io::copy(&mut decoder.take(1), &mut io::sink())? != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed rollout does not match its source",
        ));
    }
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
    if let Some(random) = stem.strip_prefix(TEMP_PREFIX) {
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
        Ok(Ok(true)) => metrics::temp_cleanup(TempCleanup::Removed),
        Ok(Ok(false)) => {}
        result => {
            metrics::temp_cleanup(TempCleanup::Failed);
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
