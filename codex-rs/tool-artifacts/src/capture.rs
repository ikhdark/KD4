use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use sha2::{Digest, Sha256};
use super::{RawOutputArtifact, ToolOutputArtifactId};

pub use super::command_log_read::read_command_log;
pub use super::command_log_read::read_command_log_cancellable;
pub use super::command_log_read::read_command_log_with_limits;

/// Plain command logs are separate from indexed source snapshots. Writes apply
/// disk backpressure instead of retaining an unbounded queue or dropping a prefix.
/// Disk exhaustion fails capture explicitly; it never turns a partial log complete.
/// Each log keeps an exact prefix of at most `MAX_COMMAND_LOG_BYTES`; later
/// producer bytes are counted as an explicit ceiling gap, never appended.
#[derive(Debug)]
pub struct RawOutputArtifactTask {
    state: Arc<Mutex<RawOutputArtifact>>,
    ready: CancellationToken,
    writer: Option<BufWriter<File>>,
    handle: Option<Arc<File>>,
    _residency: Option<File>,
    id: ToolOutputArtifactId,
    path: PathBuf,
    bytes: u64,
    digest: Sha256,
    incomplete: bool,
    /// Producer bytes not appended after the log reached its ceiling.
    ceiling_omitted: Option<u64>,
    failure: Option<String>,
    finished: bool,
}

/// Only original producer chunks enter this sink. Display decoding, cap markers
/// and cancellation/status notices never become canonical command bytes.
#[derive(Debug)]
pub struct LegacyRawCapture {
    task: Option<RawOutputArtifactTask>,
    inline: Vec<u8>,
    inline_truncated: bool,
    gap: Arc<AtomicBool>,
    attached: bool,
}

pub type SharedLegacyRawCapture = Arc<std::sync::Mutex<LegacyRawCapture>>;

tokio::task_local! {
    static LEGACY_RAW_CAPTURE: SharedLegacyRawCapture;
}

pub fn current_legacy_capture() -> Option<SharedLegacyRawCapture> {
    LEGACY_RAW_CAPTURE
        .try_with(|capture| {
            capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .attached = true;
            Arc::clone(capture)
        })
        .ok()
}

impl LegacyRawCapture {
    pub fn output_gap_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.gap)
    }

    pub fn write_chunk(&mut self, bytes: &[u8]) {
        let remaining = super::MAX_RAW_OUTPUT_ARTIFACT_BYTES.saturating_sub(self.inline.len());
        self.inline.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        self.inline_truncated |= bytes.len() > remaining;
        if let Some(task) = &mut self.task {
            task.write_chunk(bytes);
        }
    }

    pub fn mark_output_gap(&mut self) {
        self.gap.store(true, Ordering::Release);
        if let Some(task) = &mut self.task {
            task.mark_output_gap();
        }
    }
}

#[derive(Clone)]
pub struct CapturedShellOutput {
    pub artifact: RawOutputArtifact,
    pub canonical: Option<codex_tools::CanonicalToolResult>,
}

pub async fn capture_legacy_output<F: std::future::Future>(
    home: &std::path::Path,
    thread_id: &str,
    future: F,
) -> (F::Output, CapturedShellOutput) {
    let state = Arc::new(Mutex::new(RawOutputArtifact::pending(home, thread_id)));
    let capture = Arc::new(std::sync::Mutex::new(LegacyRawCapture {
        task: RawOutputArtifactTask::spawn(Some(Arc::clone(&state)), CancellationToken::new()),
        inline: Vec::new(),
        inline_truncated: false,
        gap: Arc::new(AtomicBool::new(false)),
        attached: false,
    }));
    let output = LEGACY_RAW_CAPTURE.scope(Arc::clone(&capture), future).await;
    // An admitted reader can still own a disk write after its observer stops.
    // Wait for that custody on a blocking worker, never on the async executor.
    let captured = tokio::task::spawn_blocking(move || {
        let mut capture = capture.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (capture.task.take(), std::mem::take(&mut capture.inline), capture.gap.load(Ordering::Acquire), capture.attached, capture.inline_truncated)
    }).await;
    let (mut task, inline, gap, attached, inline_truncated) = match captured {
        Ok(captured) => captured,
        Err(error) => return (output, CapturedShellOutput {
            artifact: RawOutputArtifact::Failed {
                id: None, message: format!("command output capture worker failed: {error}"),
                owned_path: None, bytes: 0,
            },
            canonical: None,
        }),
    };
    if gap && let Some(task) = task.as_mut() {
        task.mark_output_gap();
    }
    if !attached {
        drop(task);
        return (output, CapturedShellOutput {
            artifact: RawOutputArtifact::pending(home, thread_id),
            canonical: None,
        });
    }
    if let Some(task) = task {
        task.finish().await;
    }
    let artifact = state.lock().await.clone();
    let mut canonical = codex_tools::CanonicalToolResult::bytes(inline);
    canonical.complete = !gap && !inline_truncated;
    (
        output,
        CapturedShellOutput {
            artifact,
            canonical: Some(canonical),
        },
    )
}



impl RawOutputArtifactTask {
    pub fn spawn(state: Option<Arc<Mutex<RawOutputArtifact>>>, ready: CancellationToken) -> Option<Self> {
        let state = state?;
        let target = match state.try_lock() {
            Ok(state) => state.clone(),
            Err(_) => {
                ready.cancel();
                return None;
            }
        };
        Self::spawn_with_target(Some(state), ready, Some(target))
    }

    /// Binds a pending capture to a producer-reserved lookup ID. Reservation
    /// does not claim that the file already exists or that capture succeeded.
    pub fn spawn_pending_with_id(
        state: Arc<Mutex<RawOutputArtifact>>,
        ready: CancellationToken,
        id: ToolOutputArtifactId,
    ) -> Option<Self> {
        let target = state.try_lock().ok().map(|state| state.clone());
        if !matches!(target, Some(RawOutputArtifact::Pending { .. })) {
            ready.cancel();
            return None;
        }
        Self::spawn_with_target_and_id(Some(state), ready, target, Some(id))
    }

    pub fn spawn_with_target(
        state: Option<Arc<Mutex<RawOutputArtifact>>>,
        ready: CancellationToken,
        target: Option<RawOutputArtifact>,
    ) -> Option<Self> {
        Self::spawn_with_target_and_id(state, ready, target, None)
    }

    fn spawn_with_target_and_id(
        state: Option<Arc<Mutex<RawOutputArtifact>>>,
        ready: CancellationToken,
        target: Option<RawOutputArtifact>,
        reserved_id: Option<ToolOutputArtifactId>,
    ) -> Option<Self> {
        let Some(state) = state else { ready.cancel(); return None; };
        let (codex_home, thread_id, previous) = match target {
            Some(RawOutputArtifact::Pending { codex_home, thread_id }) => (codex_home, thread_id, None),
            Some(RawOutputArtifact::Stored { path, truncated, ceiling_gap, .. }) => {
                let thread = path.parent()?;
                let store = thread.parent()?;
                if !matches!(store.file_name().and_then(|s| s.to_str()), Some("tool-output" | "command-output")) {
                    ready.cancel();
                    return None;
                }
                (store.parent()?.to_path_buf(), thread.file_name()?.to_string_lossy().into_owned(), Some((path, truncated, ceiling_gap)))
            }
            _ => { ready.cancel(); return None; }
        };
        let id = reserved_id.unwrap_or_default();
        let path = codex_home.join("command-output").join(&thread_id).join(format!("{id}.log"));
        let mut capture = Self { state, ready, writer: None, handle: None, _residency: None, id, path, bytes: 0, digest: Sha256::new(),
            incomplete: false, ceiling_omitted: None, failure: None, finished: false };
        if let Some((previous, incomplete, ceiling_gap)) = previous {
            // Carry a previous ceiling gap as-is; only other loss stays unquantified.
            capture.incomplete = ceiling_gap.map_or(incomplete, |gap| gap.other_loss);
            capture.ceiling_omitted = ceiling_gap.map(|gap| gap.omitted_bytes);
            match File::open(previous) {
                Ok(mut file) => {
                    let mut buffer = [0u8; 64 * 1024];
                    loop {
                        match file.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(length) => capture.write_chunk(&buffer[..length]),
                            Err(error) => {
                                capture.failure = Some(error.to_string());
                                capture.writer.take();
                                capture.incomplete = true;
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    capture.failure = Some(error.to_string());
                    capture.writer.take();
                    capture.incomplete = true;
                }
            }
        }
        capture.publish_live();
        Some(capture)
    }

    /// Async owners call this instead of [`Self::spawn_with_target`]. Copying a
    /// previous log is disk I/O, so it runs on a blocking worker, never on the
    /// async executor.
    pub async fn spawn_with_target_off_executor(
        state: Option<Arc<Mutex<RawOutputArtifact>>>,
        ready: CancellationToken,
        target: Option<RawOutputArtifact>,
    ) -> Option<Self> {
        if !matches!(target, Some(RawOutputArtifact::Stored { .. })) {
            return Self::spawn_with_target(state, ready, target);
        }
        let ready_on_failure = ready.clone();
        match tokio::task::spawn_blocking(move || Self::spawn_with_target(state, ready, target)).await {
            Ok(task) => task,
            Err(error) => {
                tracing::warn!(%error, "command output capture setup worker failed");
                ready_on_failure.cancel();
                None
            }
        }
    }

    /// Async owners call this instead of [`Self::write_chunk`]. A chunk that
    /// stays in the write buffer is appended inline. A chunk that would open
    /// the log or reach the disk is written on a blocking worker and awaited, as
    /// the legacy exec owner does: this keeps per-chunk disk backpressure
    /// without stalling the async executor.
    pub async fn write_chunk_off_executor(task: &mut Option<Self>, output: &[u8]) {
        let Some(current) = task.as_mut() else { return; };
        let retained = current.account_chunk(output);
        if !current.write_reaches_disk(retained.len()) {
            current.write_retained_chunk(retained);
            return;
        }
        let Some(mut owned) = task.take() else { return; };
        let bytes = retained.to_vec();
        match tokio::task::spawn_blocking(move || {
            owned.write_retained_chunk(&bytes);
            owned
        })
        .await
        {
            Ok(owned) => *task = Some(owned),
            // If the task was dropped, its cleanup owns publication and
            // readiness; this observer only reports the worker failure.
            Err(error) => tracing::warn!(%error, "command output capture worker failed"),
        }
    }

    fn write_reaches_disk(&self, len: usize) -> bool {
        if len == 0 { return false; }
        match &self.writer {
            None => self.failure.is_none(),
            Some(writer) => {
                // BufWriter writes directly when a chunk is at least its
                // capacity, including an exact fit into an empty buffer.
                len >= writer.capacity()
                    || len > writer.capacity().saturating_sub(writer.buffer().len())
            }
        }
    }

    pub fn write_chunk(&mut self, output: &[u8]) {
        let retained = self.account_chunk(output);
        self.write_retained_chunk(retained);
    }

    // Keep the exact prefix up to the ceiling; count, never store, the rest.
    fn account_chunk<'a>(&mut self, output: &'a [u8]) -> &'a [u8] {
        let room = super::MAX_COMMAND_LOG_BYTES.saturating_sub(self.bytes);
        let kept = usize::try_from(room).map_or(output.len(), |room| output.len().min(room));
        if kept < output.len() {
            let omitted = (output.len() - kept) as u64;
            self.ceiling_omitted = Some(self.ceiling_omitted.unwrap_or(0).saturating_add(omitted));
            if kept == 0 {
                self.publish_live();
            }
        }
        &output[..kept]
    }

    fn write_retained_chunk(&mut self, output: &[u8]) {
        if output.is_empty() { return; }
        if self.writer.is_none()
            && self.failure.is_none()
            && let Err(error) = self.initialize_writer()
        {
            self.failure = Some(error.to_string());
            self.incomplete = true;
            return;
        }
        let Some(writer) = self.writer.as_mut() else { return; };
        if let Err(error) = writer.write_all(output) {
            self.failure = Some(error.to_string());
            self.writer.take();
            self.incomplete = true;
            return;
        }
        self.bytes = self.bytes.saturating_add(output.len() as u64);
        self.digest.update(output);
        self.publish_live();
    }

    fn initialize_writer(&mut self) -> std::io::Result<()> {
        let thread = self.path.parent().ok_or_else(|| std::io::Error::other("missing log parent"))?;
        let home = thread.parent().and_then(Path::parent).ok_or_else(|| std::io::Error::other("missing log home"))?;
        let thread_id = thread.file_name().and_then(|name| name.to_str()).ok_or_else(|| std::io::Error::other("invalid log thread"))?;
        let residency = super::artifact_residency_file(home, thread_id, false)?;
        std::fs::create_dir_all(thread)?;
        let file = OpenOptions::new().create_new(true).read(true).write(true).open(&self.path)?;
        // Retained receipts only read this plain log. Do not keep write access
        // alive after EOF: it would prevent recovery's immutable read pin.
        // On Unix the writer holds an exclusive advisory lock until terminal
        // publication. A status probe tries an exclusive independent lease;
        // the retained read handle must not keep the write lease alive.
        #[cfg(unix)]
        file.try_lock()?;
        let read_handle = match command_log_read_handle(&file, &self.path) {
            Ok(handle) => handle,
            Err(error) => {
                if let Err(cleanup_error) = discard_unpublished_command_log(&file, &self.path) {
                    tracing::warn!(%cleanup_error, "could not discard unpublished command log");
                }
                return Err(error);
            }
        };
        self.handle = Some(Arc::new(read_handle));
        self.writer = Some(BufWriter::with_capacity(64 * 1024, file));
        self._residency = Some(residency);
        Ok(())
    }

    fn ceiling_gap(&self) -> Option<super::CommandLogCeilingGap> {
        // The count is exact only for a gap that follows a full retained prefix.
        self.ceiling_omitted.map(|omitted_bytes| super::CommandLogCeilingGap {
            omitted_bytes,
            other_loss: self.incomplete || self.bytes < super::MAX_COMMAND_LOG_BYTES,
        })
    }

    /// Any loss, including the ceiling gap: never published as complete.
    fn capture_incomplete(&self) -> bool {
        self.incomplete || self.ceiling_omitted.is_some()
    }

    fn status(&self, complete: bool) -> serde_json::Value {
        let mut status = serde_json::json!({
            "complete": complete,
            "bytes": self.bytes,
            "sha256": hex::encode(self.digest.clone().finalize()),
        });
        if let Some(gap) = self.ceiling_gap() {
            status["ceiling"] = gap.metadata();
        }
        status
    }

    fn publish_live(&self) {
        let Some(handle) = &self.handle else { return; };
        if let Ok(mut state) = self.state.try_lock() {
            *state = RawOutputArtifact::Stored {
                id: self.id, path: self.path.clone(), bytes: self.bytes,
                truncated: self.capture_incomplete(), handle: Arc::clone(handle),
                finalized: false, ceiling_gap: self.ceiling_gap(),
            };
        }
    }

    pub fn mark_output_gap(&mut self) {
        self.incomplete = true;
        self.publish_live();
    }

    pub async fn finish(self) {
        if let Err(error) = tokio::task::spawn_blocking(move || self.finish_blocking()).await {
            tracing::warn!(%error, "command output finalization worker failed");
        }
    }

    /// Finalize on an existing blocking owner without nesting blocking jobs.
    pub fn finish_blocking(mut self) {
        let artifact = if self.handle.is_none() && self.failure.is_none() && !self.capture_incomplete() {
            // Publish known-empty capture without allocating a recovery log.
            RawOutputArtifact::Empty
        } else if let Some(mut writer) = self.writer.take() {
            let result = (|| {
                writer.flush()?;
                writer.get_ref().sync_all()?;
                let handle = Arc::clone(self.handle.as_ref().ok_or_else(|| std::io::Error::other("command log handle unavailable"))?);
                let status = self.status(!self.capture_incomplete());
                codex_file_system::write_bytes_atomically(
                    &self.path.with_extension("status"), &serde_json::to_vec(&status)?,
                )?;
                Ok::<_, std::io::Error>(handle)
            })();
            match result {
                Ok(handle) => RawOutputArtifact::Stored {
                    id: self.id, path: self.path.clone(), bytes: self.bytes,
                    truncated: self.capture_incomplete(), handle, finalized: true,
                    ceiling_gap: self.ceiling_gap(),
                },
                Err(error) => self.failed(error.to_string()),
            }
        } else {
            self.failed(self.failure.clone().unwrap_or_else(|| "command log unavailable".into()))
        };
        *self.state.blocking_lock() = artifact;
        self.finished = true;
        self.ready.cancel();
    }

    fn failed(&self, message: String) -> RawOutputArtifact {
        RawOutputArtifact::Failed { id: self.handle.as_ref().map(|_| self.id), message, owned_path: self.handle.as_ref().map(|_| self.path.clone()), bytes: self.bytes }
    }
}

impl Drop for RawOutputArtifactTask {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        let failed = self.failed("command output capture ended before finalization".into());
        if self.handle.is_none()
            && let Ok(mut state) = self.state.try_lock()
        {
            *state = failed;
            drop(state);
            self.ready.cancel();
            return;
        }

        // Producer bytes after abandonment are unknown. Even a ceiling gap
        // is only a lower bound, and the terminal status is never complete.
        self.incomplete = true;
        let status = self.handle.as_ref().map(|_| self.status(false));
        let cleanup = AbandonedRawOutput {
            state: Arc::clone(&self.state),
            ready: self.ready.clone(),
            writer: self.writer.take(),
            _read_handle: self.handle.take(),
            _residency: self._residency.take(),
            status,
            bytes: self.bytes,
            failed,
        };
        let job = AbandonedRawOutputJob(Some(cleanup));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(move || job.run()));
        } else {
            drop(job);
        }
    }
}

struct AbandonedRawOutput {
    state: Arc<Mutex<RawOutputArtifact>>,
    ready: CancellationToken,
    writer: Option<BufWriter<File>>,
    _read_handle: Option<Arc<File>>,
    _residency: Option<File>,
    status: Option<serde_json::Value>,
    bytes: u64,
    failed: RawOutputArtifact,
}

impl AbandonedRawOutput {
    fn finish(mut self) {
        // Keep the write handle through status publication so a reader
        // distinguishes in-flight finalization from an orphan.
        let (write_handle, prefix_confirmed) = self.writer.take().map_or((None, false), |mut writer| {
            let flushed = writer.flush().is_ok();
            // Do not let BufWriter retry writes after the prefix is described.
            let (file, _) = writer.into_parts();
            let confirmed =
                flushed && file.metadata().is_ok_and(|metadata| metadata.len() == self.bytes);
            (Some(file), confirmed)
        });
        if let Some(mut status) = self.status {
            if !prefix_confirmed {
                status["sha256"] = serde_json::Value::Null;
            }
            if let RawOutputArtifact::Failed { owned_path: Some(path), .. } = &self.failed
                && let Ok(bytes) = serde_json::to_vec(&status)
            {
                let _ = codex_file_system::write_bytes_atomically(&path.with_extension("status"), &bytes);
            }
        }
        drop(write_handle);
        *self.state.blocking_lock() = self.failed;
        self.ready.cancel();
    }
}

// Use an independent blocking thread when no runtime is available, or when
// shutdown discards an unstarted Tokio job. Dropping the job must not flush
// BufWriter on the executor.
struct AbandonedRawOutputJob(Option<AbandonedRawOutput>);

impl AbandonedRawOutputJob {
    fn run(mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup.finish();
        }
    }
}

impl Drop for AbandonedRawOutputJob {
    fn drop(&mut self) {
        let Some(cleanup) = self.0.take() else { return; };
        let custody = Arc::new(std::sync::Mutex::new(Some(cleanup)));
        let worker_custody = Arc::clone(&custody);
        let worker = std::thread::Builder::new()
            .name("command-log-cleanup".into())
            .spawn(move || {
                let cleanup = worker_custody
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(cleanup) = cleanup {
                    cleanup.finish();
                }
            });
        if let Err(error) = worker {
            tracing::warn!(%error, "could not start abandoned command output cleanup");
            let cleanup = custody
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut cleanup) = cleanup {
                // No blocking worker is available. Do not implicitly flush on
                // this thread or describe an unconfirmed prefix as complete.
                if let Some(writer) = cleanup.writer.take() {
                    drop(writer.into_parts());
                }
                if let Ok(mut state) = cleanup.state.try_lock() {
                    *state = cleanup.failed;
                }
                cleanup.ready.cancel();
            }
        }
    }
}

#[cfg(windows)]
fn discard_unpublished_command_log(file: &File, _path: &Path) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileDispositionInfo, ReOpenFile, SetFileInformationByHandle,
    };

    // Acquire delete access only on failure. Do not make a successful log
    // write depend on delete permissions, or reopen a mutable pathname.
    // SAFETY: the original disk handle still pins the created object.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a new owned handle; transfer it once.
    let rollback = unsafe { File::from_raw_handle(handle) };
    let mut info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: rollback has DELETE access and the buffer matches the class.
    let result = unsafe {
        SetFileInformationByHandle(
            rollback.as_raw_handle(),
            FileDispositionInfo,
            (&mut info as *mut FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn discard_unpublished_command_log(file: &File, path: &Path) -> std::io::Result<()> {
    // Only remove a path that still names the unpublished object we own.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = file.metadata()?;
        let current = std::fs::symlink_metadata(path)?;
        if current.is_file() && original.dev() == current.dev() && original.ino() == current.ino() {
            return std::fs::remove_file(path);
        }
    }
    let _ = (file, path);
    Err(std::io::Error::other("command log path ownership could not be verified"))
}

#[cfg(not(windows))]
fn command_log_read_handle(file: &File, path: &Path) -> std::io::Result<File> {
    let (read, _) = super::open_regular_artifact(path)
        .map_err(|error| std::io::Error::other(error.for_model()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = file.metadata()?;
        let current = read.metadata()?;
        if original.dev() != current.dev() || original.ino() != current.ino() {
            return Err(std::io::Error::other("command log path no longer names its writer"));
        }
    }
    let _ = file;
    Ok(read)
}

#[cfg(windows)]
fn command_log_read_handle(file: &File, _path: &Path) -> std::io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
    };
    // Reopen the same object, never the mutable pathname. The producer keeps its
    // original write handle until finish; all published snapshots get read access.
    // SAFETY: `file` owns a live synchronous disk handle. A successful reopen
    // returns a new owned handle, transferred exactly once into File below.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, 0) };
    if handle == INVALID_HANDLE_VALUE {
        // Unsupported filesystems retain the old capture behavior and simply
        // miss the optional recovery cache while their write handle is alive.
        file.try_clone()
    } else {
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}
