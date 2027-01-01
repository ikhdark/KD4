//! The command-log writer: ceiling, prefix digest, live state and finalization.

mod abandoned;
mod log_handle;

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use sha2::{Digest, Sha256};
use super::{RawOutputArtifact, ToolOutputArtifactId};

pub use super::command_log_read::read_command_log;
pub use super::command_log_read::read_command_log_with_origin;
use abandoned::AbandonedRawOutput;
use abandoned::AbandonedRawOutputJob;
use log_handle::command_log_read_handle;
use log_handle::discard_unpublished_command_log;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(super) const COMMAND_STATUS_LIMIT: usize = 4096;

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
    origin_call_id: Option<String>,
    bytes: u64,
    digest: Sha256,
    streams: crate::command_log::StreamIndex,
    incomplete: bool,
    /// Producer bytes not appended after the log reached its ceiling.
    ceiling_omitted: Option<u64>,
    failure: Option<String>,
    finished: bool,
}

impl RawOutputArtifactTask {
    /// Binds a pending capture to a producer-reserved lookup ID. Reservation
    /// does not claim that the file already exists or that capture succeeded.
    pub fn spawn_pending_with_id(
        state: Arc<Mutex<RawOutputArtifact>>,
        id: ToolOutputArtifactId,
    ) -> Option<Self> {
        let target = state.try_lock().ok().map(|state| state.clone());
        if !matches!(target, Some(RawOutputArtifact::Pending { .. })) {
            return None;
        }
        Self::spawn_with_target_and_id(Some(state), CancellationToken::new(), target, Some(id))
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
        let (codex_home, thread_id, origin_call_id, previous) = match target {
            Some(RawOutputArtifact::Pending { codex_home, thread_id, origin_call_id }) =>
                (codex_home, thread_id, origin_call_id, None),
            Some(RawOutputArtifact::Stored { path, truncated, ceiling_gap, .. }) => {
                let thread = path.parent()?;
                let store = thread.parent()?;
                if !matches!(store.file_name().and_then(|s| s.to_str()), Some("tool-output" | "command-output")) {
                    ready.cancel();
                    return None;
                }
                (store.parent()?.to_path_buf(), thread.file_name()?.to_string_lossy().into_owned(), None, Some((path, truncated, ceiling_gap)))
            }
            _ => { ready.cancel(); return None; }
        };
        let id = reserved_id.unwrap_or_default();
        let path = codex_home.join("command-output").join(&thread_id).join(format!("{id}.log"));
        let mut capture = Self { state, ready, writer: None, handle: None, _residency: None, id, path, origin_call_id, bytes: 0, digest: Sha256::new(), streams: Default::default(),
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
    /// the log or reach the disk is written on a blocking worker and awaited,
    /// keeping per-chunk disk backpressure without stalling the async executor.
    pub async fn write_chunk_off_executor(task: &mut Option<Self>, output: &[u8]) {
        Self::write_stream_chunk_off_executor(task, output, None).await;
    }

    pub async fn write_stream_chunk_off_executor(
        task: &mut Option<Self>,
        output: &[u8],
        stream: Option<&codex_protocol::protocol::ExecOutputStream>,
    ) {
        let Some(current) = task.as_mut() else { return; };
        let retained = current.account_chunk(output);
        if let Some(stream) = stream {
            current.streams.record(current.bytes, stream, retained, output.len() - retained.len());
        }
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
        let read_handle = match command_log_read_handle(&file) {
            Ok(handle) => handle,
            Err(error) => {
                if let Err(cleanup_error) = discard_unpublished_command_log(&file) {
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
                let mut status = self.status(!self.capture_incomplete());
                if let Err(error) = self.streams.publish(&self.path, &mut status) {
                    tracing::warn!(%error, "retaining mixed command output without a pipe index");
                }
                // Publish provenance with terminal status, never on a live
                // handle or abandoned capture. It must not crowd out status.
                if let Some(call) = &self.origin_call_id {
                    status["producer"] = serde_json::json!({
                        "artifact_id": self.id.to_string(),
                        "thread_id": self.path.parent().and_then(Path::file_name).and_then(|name| name.to_str()),
                        "call_id": call,
                    });
                    if codex_protocol::artifact::script_pages::serialized_len(&status)
                        .map_or(true, |len| len > COMMAND_STATUS_LIMIT)
                    {
                        if let Some(object) = status.as_object_mut() {
                            object.remove("producer");
                        }
                    }
                }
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
