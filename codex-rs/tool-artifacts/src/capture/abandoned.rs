//! Owns finishing a capture whose task was dropped.

use std::fs::File;
use std::io::BufWriter;
use std::io::Write;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::super::RawOutputArtifact;

pub(super) struct AbandonedRawOutput {
    pub(super) state: Arc<Mutex<RawOutputArtifact>>,
    pub(super) ready: CancellationToken,
    pub(super) writer: Option<BufWriter<File>>,
    pub(super) _read_handle: Option<Arc<File>>,
    pub(super) _residency: Option<File>,
    pub(super) status: Option<serde_json::Value>,
    pub(super) bytes: u64,
    pub(super) failed: RawOutputArtifact,
}

impl AbandonedRawOutput {
    pub(super) fn finish(mut self) {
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
pub(super) struct AbandonedRawOutputJob(pub(super) Option<AbandonedRawOutput>);

impl AbandonedRawOutputJob {
    pub(super) fn run(mut self) {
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
            tracing::warn!(target: super::LOG_TARGET, %error, "could not start abandoned command output cleanup");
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
