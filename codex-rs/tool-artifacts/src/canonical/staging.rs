//! Bound staging across workers and processes; recover and install pending segments.
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::{
    LogicalArtifactSegment, MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, ToolOutputArtifactId, artifact_residency_file,
    configure_no_follow_open, logical_segment_path, open_regular_artifact, remaining_admission_time,
    sync_parent_directory,
};
use crate::canonical::metadata::{
    MAX_CANONICAL_LINE_OFFSETS, MAX_CANONICAL_METADATA_BYTES, canonical_invariant_metadata_bytes,
    canonical_staged_len,
};
#[cfg(windows)]
use crate::immutable_snapshot_cache;

const ARTIFACT_STAGE_WORKERS: usize = 4;
const ARTIFACT_STAGE_BYTE_CAPACITY: u32 = 1024 * 1024 * 1024;
// Well inside the default nested tool timeout; staging itself is short.
pub(crate) const ARTIFACT_STAGE_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(10);


// Separate from retention admission: slow staging does not hold the global
// retention lock. Reserve both worker count and body/metadata workspace before cloning.
pub(crate) async fn admit_artifact_stage(
    canonical: &CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), String> {
    static COUNT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    static BYTES: OnceLock<Arc<Semaphore>> = OnceLock::new();
    admit_artifact_stage_from(
        COUNT.get_or_init(|| Arc::new(Semaphore::new(ARTIFACT_STAGE_WORKERS))),
        BYTES.get_or_init(|| Arc::new(Semaphore::new(ARTIFACT_STAGE_BYTE_CAPACITY as usize))),
        ARTIFACT_STAGE_BYTE_CAPACITY,
        canonical,
        deadline,
    )
    .await
}

// Holders keep both permits until commit, so one parallel batch of reads can
// saturate admission briefly. Wait a bounded time for a release rather than
// discarding the evidence at once. A waiter holds no slot or file, and at most a
// worker permit while it waits for workspace; those waits and native-slot
// admission share one deadline. Dropping it (caller cancellation)
// releases anything acquired and leaves the queue intact; a holder stalled on
// storage still ends the wait at the bound with a named limit.
async fn admit_artifact_stage_from(
    count: &Arc<Semaphore>,
    bytes: &Arc<Semaphore>,
    byte_capacity: u32,
    canonical: &CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), String> {
    let staged_len = canonical_staged_len(canonical) as u64;
    let simple_metadata = canonical.json_pointers.is_empty()
        && canonical.sections.is_empty() && canonical.unavailable_ranges.is_empty();
    // The exact metadata sizing and line scan run only after admission. An
    // address-free result needs only a bounded potential line index; arbitrary
    // addresses reserve their existing sidecar ceiling.
    let metadata_bound = if simple_metadata {
        4096 + 256 + staged_len.saturating_add(1).min(MAX_CANONICAL_LINE_OFFSETS as u64) * 21
            + staged_len.div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64).max(1) * 256
    } else {
        // Count into a bounded sink before the storage snapshot clones keys,
        // child directories and section labels.
        canonical_invariant_metadata_bytes(canonical, 0)?;
        MAX_CANONICAL_METADATA_BYTES
    };
    let charge = staged_len.saturating_mul(2)
        .saturating_add(metadata_bound.saturating_mul(3))
        .max(64 * 1024);
    // No release can admit a charge above the whole workspace; do not wait for one.
    let charge = u32::try_from(charge)
        .ok()
        .filter(|charge| *charge <= byte_capacity)
        .ok_or_else(|| "artifact staging byte limit exceeded".to_string())?;
    let count = tokio::time::timeout_at(deadline, Arc::clone(count).acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|_| tokio::time::Instant::now() < deadline)
        .ok_or_else(|| {
            format!(
                "artifact staging worker limit reached; no worker was released within {}ms",
                ARTIFACT_STAGE_ADMISSION_WAIT.as_millis()
            )
        })?;
    let bytes = tokio::time::timeout_at(deadline, Arc::clone(bytes).acquire_many_owned(charge))
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|_| tokio::time::Instant::now() < deadline)
        .ok_or_else(|| {
            format!(
                "artifact staging byte limit reached; workspace was not released within {}ms",
                ARTIFACT_STAGE_ADMISSION_WAIT.as_millis()
            )
        })?;
    Ok((count, bytes))
}

// Four stable native lock files bound staging across every process sharing a
// home. Each slot records its generation before writing data; after a crash it
// cannot be reused until that exact generation's pending files are reclaimed.
// This is independent of the retention lock, which never covers staging IO.
#[derive(Serialize, Deserialize)]
struct StageSlotRecord {
    thread: String,
    id: String,
    tag: String,
}

pub(crate) struct NativeStageSlot {
    _lock: File,
    root: PathBuf,
    record_path: PathBuf,
    next_path: PathBuf,
}

impl NativeStageSlot {
    fn acquire(home: &Path, deadline: tokio::time::Instant) -> std::io::Result<Self> {
        remaining_admission_time(deadline)?;
        let directory = home.join("tool-output-staging");
        match std::fs::create_dir(&directory) {
            Ok(()) => sync_parent_directory(&directory)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let mut last_error = None;
        for index in 0..4 {
            remaining_admission_time(deadline)?;
            let path = directory.join(format!("slot-{index}.lock"));
            let open = |create| {
                let mut options = File::options();
                options.read(true).write(true).create_new(create);
                configure_no_follow_open(&mut options);
                options.open(&path)
            };
            let file = match open(true) {
                Ok(file) => {
                    file.sync_all()?;
                    sync_parent_directory(&path)?;
                    file
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => open(false)?,
                Err(error) => return Err(error),
            };
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("invalid staging slot"));
            }
            remaining_admission_time(deadline)?;
            if let Err(error) = file.try_lock() {
                last_error = Some(std::io::Error::from(error));
                continue;
            }
            remaining_admission_time(deadline)?;
            let mut slot = Self {
                _lock: file,
                root: home.join("tool-output"),
                record_path: path.with_extension("json"),
                next_path: path.with_extension("next"),
            };
            match slot.recover_previous() {
                Ok(()) => {
                    // Finish recovery under the lock, but do not admit an expired slot.
                    remaining_admission_time(deadline)?;
                    return Ok(slot);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "shared artifact staging capacity exhausted",
            )
        }))
    }

    fn recover_previous(&mut self) -> std::io::Result<()> {
        let mut options = File::options();
        options.read(true);
        configure_no_follow_open(&mut options);
        let file = match options.open(&self.record_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return self.clear(),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() || file.metadata()?.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "invalid or oversized staging slot record",
            ));
        }
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record grew beyond its limit",
            ));
        }
        if !bytes.is_empty() {
            let record: StageSlotRecord =
                serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            let thread = Path::new(&record.thread);
            if thread.components().count() != 1
                || !matches!(
                    thread.components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(std::io::Error::other("invalid staging owner namespace"));
            }
            let id = record
                .id
                .parse::<ToolOutputArtifactId>()
                .map_err(std::io::Error::other)?;
            let tag = uuid::Uuid::parse_str(&record.tag).map_err(std::io::Error::other)?;
            cleanup_stage_generation(&self.root.join(thread), id, tag)?;
        }
        self.clear()
    }

    pub(crate) fn record(
        &mut self,
        directory: &Path,
        id: ToolOutputArtifactId,
        tag: uuid::Uuid,
    ) -> std::io::Result<()> {
        if directory.parent() != Some(self.root.as_path()) {
            return Err(std::io::Error::other("invalid staging directory"));
        }
        let record = StageSlotRecord {
            thread: directory
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| std::io::Error::other("invalid staging thread"))?
                .to_owned(),
            id: id.to_string(),
            tag: tag.to_string(),
        };
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record exceeds its limit",
            ));
        }
        // The lock inode never moves. A fixed-size, fixed-name next generation
        // makes short writes/crashes retryable without accumulating temp files.
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        configure_no_follow_open(&mut options);
        let mut file = options.open(&self.next_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&self.next_path, &self.record_path)?;
        sync_parent_directory(&self.record_path)
    }

    fn clear(&mut self) -> std::io::Result<()> {
        let mut changed = false;
        for path in [&self.record_path, &self.next_path] {
            match std::fs::remove_file(path) {
                Ok(()) => changed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if changed {
            sync_parent_directory(&self.record_path)
        } else {
            Ok(())
        }
    }
}

pub(crate) async fn reserve_native_stage_slot(
    home: PathBuf,
    admission: (OwnedSemaphorePermit, OwnedSemaphorePermit),
    deadline: tokio::time::Instant,
) -> Result<
    (
        (OwnedSemaphorePermit, OwnedSemaphorePermit),
        NativeStageSlot,
    ),
    String,
> {
    // The worker, not its cancellable observer, owns admission while storage is blocked.
    tokio::task::spawn_blocking(move || {
        acquire_native_stage_slot_blocking(&home, deadline).map(|slot| (admission, slot))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

pub(crate) fn acquire_native_stage_slot_blocking(
    home: &Path,
    deadline: tokio::time::Instant,
) -> std::io::Result<NativeStageSlot> {
    // Another process can hold every slot. Spend only the time left by
    // in-process admission, including time queued for this worker.
    loop {
        match NativeStageSlot::acquire(home, deadline) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(
                    remaining_admission_time(deadline)?.min(std::time::Duration::from_millis(50)),
                );
            }
            result => return result,
        }
    }
}

fn cleanup_stage_generation(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
) -> std::io::Result<()> {
    let segments = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
        .div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64);
    for index in 0..=segments {
        match std::fs::remove_file(staged_segment_path_for_tag(
            directory,
            id,
            tag,
            index as u32,
        )) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    remove_stage_owner_marker(directory, id, tag)
}

fn remove_stage_owner_marker(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
) -> std::io::Result<()> {
    match std::fs::remove_file(directory.join(format!(".{id}.stage-{tag}.stage"))) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}


pub(crate) struct StageOwner {
    pub(crate) directory: PathBuf,
    pub(crate) id: ToolOutputArtifactId,
    pub(crate) tag: uuid::Uuid,
    _file: Option<File>,
    // Drop releases admission only after pending-file cleanup, even when a
    // stalled filesystem holds the commit worker inside this destructor.
    pub(crate) _admission: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    pub(crate) _shared_slot: Option<NativeStageSlot>,
    pub(crate) pending_segments_installed: bool,
}

impl StageOwner {
    pub(crate) fn acquire(directory: &Path, id: ToolOutputArtifactId, create: bool) -> std::io::Result<Self> {
        let tag = uuid::Uuid::new_v4();
        Self::open(directory, id, tag, create)
    }

    fn open(
        directory: &Path,
        id: ToolOutputArtifactId,
        tag: uuid::Uuid,
        create: bool,
    ) -> std::io::Result<Self> {
        let path = directory.join(format!(".{id}.stage-{tag}.stage"));
        let mut options = File::options();
        options.read(true).write(true).create_new(create);
        configure_no_follow_open(&mut options);
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("invalid artifact stage owner"));
        }
        file.try_lock().map_err(std::io::Error::from)?;
        Ok(Self {
            directory: directory.to_owned(),
            id,
            tag,
            _file: Some(file),
            _admission: None,
            _shared_slot: None,
            pending_segments_installed: false,
        })
    }
}

impl Drop for StageOwner {
    fn drop(&mut self) {
        // The OS lock, not an age or PID guess, proves these files have no
        // other stage owner. Never touch installed canonical segments.
        let cleanup = if self.pending_segments_installed {
            remove_stage_owner_marker(&self.directory, self.id, self.tag)
        } else {
            cleanup_stage_generation(&self.directory, self.id, self.tag)
        };
        if cleanup.is_err() {
            return;
        }
        if let Some(slot) = self._shared_slot.as_mut()
            && let Err(error) = slot.clear()
        {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact staging slot remains retryable");
        }
    }
}

pub(crate) fn recover_abandoned_stages(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some((id, tag)) = name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(".stage"))
            .and_then(|name| name.split_once(".stage-"))
            .and_then(|(id, tag)| {
                Some((
                    id.parse::<ToolOutputArtifactId>().ok()?,
                    uuid::Uuid::parse_str(tag).ok()?,
                ))
            })
        {
            // A live stage keeps this exclusive lock through commit/rollback.
            if let Ok(owner) = StageOwner::open(directory, id, tag, false) {
                drop(owner);
            }
        }
    }
    // Upgrade cleanup for pre-manifest stages is allowed only when the whole
    // thread has no live reader/writer, including another process's session.
    let Some(home) = directory.parent().and_then(Path::parent) else {
        return;
    };
    let Some(thread) = directory.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Ok(_exclusive) = artifact_residency_file(home, thread, true) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix('.')
            .and_then(|name| name.split_once(".segment-"))
            .is_some_and(|(owner, suffix)| {
                owner.split_once(".stage-").map_or_else(
                    || owner.parse::<ToolOutputArtifactId>().is_ok(),
                    |(id, tag)| {
                        id.parse::<ToolOutputArtifactId>().is_ok()
                            && uuid::Uuid::parse_str(tag).is_ok()
                    },
                ) && suffix.strip_suffix(".pending").is_some_and(|index| {
                    index.len() == 6 && index.bytes().all(|b| b.is_ascii_digit())
                })
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(crate) struct StagedLogicalSegment {
    pub(crate) index: u32,
    pub(crate) range: CanonicalByteRange,
    pub(crate) path: PathBuf,
    pub(crate) shared: bool,
}

pub(crate) fn staged_logical_segment_path(owner: &StageOwner, index: u32) -> PathBuf {
    staged_segment_path_for_tag(&owner.directory, owner.id, owner.tag, index)
}

fn staged_segment_path_for_tag(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
    index: u32,
) -> PathBuf {
    directory.join(format!(".{id}.stage-{tag}.segment-{index:06}.pending"))
}

fn remove_staged_logical_segments_blocking(segments: &[StagedLogicalSegment]) {
    for segment in segments {
        let _ = std::fs::remove_file(&segment.path);
    }
}

fn write_staged_logical_segment_blocking(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub(crate) fn stage_logical_segments_blocking(
    owner: &StageOwner,
    bytes: &[u8],
    canonical_start: u64,
    first_index: u32,
) -> Result<Vec<StagedLogicalSegment>, (u64, PathBuf, std::io::Error)> {
    let mut staged = Vec::new();
    for (offset, chunk) in bytes.chunks(MAX_RAW_OUTPUT_ARTIFACT_BYTES).enumerate() {
        let index = first_index + offset as u32;
        let start = canonical_start + offset as u64 * MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64;
        let path = staged_logical_segment_path(owner, index);
        if let Err(err) = write_staged_logical_segment_blocking(&path, chunk) {
            let _ = std::fs::remove_file(&path);
            remove_staged_logical_segments_blocking(&staged);
            return Err((canonical_start, path, err));
        }
        staged.push(StagedLogicalSegment {
            index,
            range: CanonicalByteRange::new(start, start + chunk.len() as u64),
            path,
            shared: false,
        });
    }
    if bytes.is_empty() && first_index == 0 {
        let path = staged_logical_segment_path(owner, 0);
        if let Err(err) = write_staged_logical_segment_blocking(&path, &[]) {
            let _ = std::fs::remove_file(&path);
            return Err((canonical_start, path, err));
        }
        staged.push(StagedLogicalSegment {
            index: 0,
            range: CanonicalByteRange::new(canonical_start, canonical_start),
            path,
            shared: false,
        });
    }
    Ok(staged)
}

pub(crate) fn retained_staged_segment(
    segment: &StagedLogicalSegment,
    retained_bytes: u64,
) -> Option<LogicalArtifactSegment> {
    if segment.index != 0 && segment.range.start >= retained_bytes && !segment.range.is_empty() {
        return None;
    }
    Some(LogicalArtifactSegment {
        index: segment.index,
        range: CanonicalByteRange::new(segment.range.start, segment.range.end.min(retained_bytes)),
    })
}

pub(crate) fn install_staged_logical_segments_blocking(
    final_path: &Path,
    staged: Vec<StagedLogicalSegment>,
    retained_bytes: u64,
) -> Result<Vec<LogicalArtifactSegment>, (u64, PathBuf, std::io::Error)> {
    // Every installed segment is rolled back on failure. Only the prefix
    // preceding this operation remains recoverable (zero for a new artifact).
    let retained_prefix = staged
        .first()
        .map_or(retained_bytes, |segment| segment.range.start);
    let mut installed: Vec<LogicalArtifactSegment> = Vec::new();
    for segment in staged {
        let Some(retained_segment) = retained_staged_segment(&segment, retained_bytes) else {
            match std::fs::remove_file(&segment.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    for installed_segment in &installed {
                        let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
                    }
                    return Err((retained_prefix, segment.path, error));
                }
            }
            continue;
        };
        let end = retained_segment.range.end;
        if end < segment.range.end && segment.shared {
            // Quota truncation must never mutate a shared immutable inode.
            // Detach only this invocation's staged link before writing its prefix.
            let detached = (|| -> std::io::Result<()> {
                let (file, _) = open_regular_artifact(&segment.path)
                    .map_err(|error| std::io::Error::other(error.for_model()))?;
                let mut bytes = Vec::new();
                file.take(end - segment.range.start).read_to_end(&mut bytes)?;
                std::fs::remove_file(&segment.path)?;
                write_staged_logical_segment_blocking(&segment.path, &bytes)
            })();
            if let Err(error) = detached {
                for installed_segment in &installed {
                    let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
                }
                return Err((retained_prefix, segment.path, error));
            }
        }
        if end < segment.range.end && !segment.shared {
            match std::fs::OpenOptions::new().write(true).open(&segment.path) {
                Ok(file) => {
                    if let Err(err) = file.set_len(end.saturating_sub(segment.range.start)) {
                        for installed_segment in &installed {
                            let _ = std::fs::remove_file(logical_segment_path(
                                final_path,
                                installed_segment.index,
                            ));
                        }
                        return Err((retained_prefix, segment.path, err));
                    }
                    if let Err(err) = file.sync_all() {
                        for installed_segment in &installed {
                            let _ = std::fs::remove_file(logical_segment_path(
                                final_path,
                                installed_segment.index,
                            ));
                        }
                        return Err((retained_prefix, segment.path, err));
                    }
                }
                Err(err) => {
                    for installed_segment in &installed {
                        let _ = std::fs::remove_file(logical_segment_path(
                            final_path,
                            installed_segment.index,
                        ));
                    }
                    return Err((retained_prefix, segment.path, err));
                }
            }
        }
        let destination = logical_segment_path(final_path, segment.index);
        #[cfg(windows)]
        let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&destination);
        if let Err(err) = std::fs::rename(&segment.path, &destination) {
            for installed_segment in &installed {
                let _ =
                    std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
            }
            return Err((retained_prefix, segment.path, err));
        }
        installed.push(retained_segment);
    }
    if let Err(err) = sync_parent_directory(final_path) {
        for installed_segment in &installed {
            let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
        }
        return Err((retained_prefix, final_path.to_path_buf(), err));
    }
    Ok(installed)
}
