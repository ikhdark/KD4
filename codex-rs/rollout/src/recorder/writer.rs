use std::borrow::Cow;
use std::io::Error as IoError;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_git_utils::RepositoryContext;
use codex_git_utils::collect_git_info;
use codex_git_utils::get_git_repo_root;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tracing::error;
use tracing::trace;
use tracing::warn;

use crate::compression;

use super::CapturedRolloutItem;
use super::JsonlWriter;
use super::LogFileInfo;
use super::MaintenanceDecision;
use super::RolloutCmd;
use super::RolloutRecorder;
use super::RolloutWriterTask;
use super::append::ensure_rollout_is_newline_terminated;
use super::append::open_log_file;
use super::append::open_log_file_with_options;
use super::append::open_rollout_for_append;
use super::is_unrecoverable_rollout_append_error;
use super::lifecycle::share_io_error;
use super::sync_rollout_namespace;

impl RolloutRecorder {
    async fn existing_rollout_state(
        path: &Path,
    ) -> std::io::Result<(bool, crate::ToolManifestDictionary)> {
        let mut has_session_meta = false;
        let mut manifests = crate::ToolManifestDictionary::default();
        let mut parse_errors = 0usize;
        let mut reader = compression::open_rollout_line_reader(path).await?;
        reader.enroll_payload_dependencies();
        while let Some(line) = reader.next_line().await? {
            // Enrolled replay references arrive size-checked but undecoded; they
            // carry neither session metadata nor tool manifests.
            if line.trim().is_empty() || crate::payload_artifact::is_context_replay_reference(&line) {
                continue;
            }
            let Ok(rollout_line) = serde_json::from_str::<RolloutLine>(line.trim()) else {
                parse_errors = parse_errors.saturating_add(1);
                continue;
            };
            match rollout_line.item {
                RolloutItem::SessionMeta(_) => has_session_meta = true,
                RolloutItem::ToolManifest(manifest) => {
                    if let Err(err) = manifests.apply(&manifest) {
                        tracing::warn!(target: super::LOG_TARGET, %err, "failed to reconstruct persisted tool manifest");
                    }
                }
                _ => {}
            }
        }
        if parse_errors > 0 {
            warn!(target: super::LOG_TARGET,
                ?path,
                parse_errors,
                "skipped malformed rollout records while reconstructing persisted state"
            );
        }
        Ok((has_session_meta, manifests))
    }
}

/// Mutable state owned by the background rollout writer.
///
/// Items are first appended to `pending_items`; persist/flush/shutdown remove each item from that
/// queue only after it is written successfully. I/O failures drop the file handle but keep the
/// unwritten suffix so the next barrier can reopen the file and retry.
struct RolloutWriterState {
    writer: Option<JsonlWriter>,
    payload_sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
    residency: Option<(Arc<compression::RolloutAppendLock>, Arc<std::fs::File>)>,
    deferred_log_file_info: Option<LogFileInfo>,
    pending_items: Vec<CapturedRolloutItem>,
    meta: Option<SessionMeta>,
    prepared_meta: Option<CapturedRolloutItem>,
    thread_id: Option<ThreadId>,
    cwd: PathBuf,
    known_repository_context: Option<Option<RepositoryContext>>,
    rollout_path: PathBuf,
    last_logged_error: Option<String>,
    retry_blocked_error: Option<String>,
    tool_manifests: crate::ToolManifestDictionary,
    last_settings: Option<serde_json::Value>,
    settings_prefix_len: Option<u64>,
    namespace_sync_pending: bool,
}

impl RolloutWriterState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        writer: Option<JsonlWriter>,
        deferred_log_file_info: Option<LogFileInfo>,
        meta: Option<SessionMeta>,
        cwd: PathBuf,
        known_repository_context: Option<Option<RepositoryContext>>,
        rollout_path: PathBuf,
        thread_id: Option<ThreadId>,
        tool_manifests: crate::ToolManifestDictionary,
    ) -> Self {
        let residency = writer.as_ref().map(|writer| {
            (
                Arc::clone(&writer._append_lock),
                Arc::clone(&writer._payload_retention),
            )
        });
        let payload_sync_owner = writer.as_ref()
            .map(|writer| Arc::clone(&writer._payload_sync_owner))
            .unwrap_or_else(|| crate::payload_artifact::PayloadSyncOwner::new(&rollout_path));
        Self {
            writer,
            payload_sync_owner,
            residency,
            deferred_log_file_info,
            pending_items: Vec::new(),
            meta,
            prepared_meta: None,
            thread_id,
            cwd,
            known_repository_context,
            rollout_path,
            last_logged_error: None,
            retry_blocked_error: None,
            tool_manifests,
            last_settings: None,
            settings_prefix_len: None,
            namespace_sync_pending: true,
        }
    }

    fn add_items(&mut self, items: Vec<CapturedRolloutItem>) {
        for captured in items {
            match captured.canonical_item() {
                // The recorder owns the single canonical metadata slot. Inherited history must
                // never append another session_meta record.
                Some(RolloutItem::SessionMeta(_)) => {
                    trace!(target: super::LOG_TARGET,
                        "ignoring inherited session metadata; recorder owns the canonical record"
                    );
                }
                Some(RolloutItem::ToolManifest(manifest)) => {
                    // Encoding rewrites the payload, never when it happened.
                    let encoded = match self.tool_manifests.encode_item(manifest) {
                        Ok(encoded) => encoded,
                        Err(err) => {
                            tracing::warn!(target: super::LOG_TARGET, %err, "failed to encode tool manifest; preserving input record");
                            manifest.clone()
                        }
                    };
                    self.pending_items
                        .push(captured.with_item(RolloutItem::ToolManifest(encoded)));
                }
                // Every sampling request's usage is retained. One record per
                // turn cannot show which request grew the prefix, what each
                // request's cache hit rate was, or where context was spent, so
                // coalescing them removes the primary signal this fork is
                // optimized against.
                _ => self.pending_items.push(captured),
            }
        }
    }

    async fn flush_if_materialized(&mut self) {
        // One automatic recovery episode per degradation. New additions may
        // consume bounded admission, but only an explicit barrier retries I/O.
        if self.is_deferred() || self.last_logged_error.is_some() {
            return;
        }
        // Every failed attempt already recorded either recovery or a terminal block.
        let _ = self.write_pending_with_recovery("record").await;
    }

    async fn persist(&mut self) -> std::io::Result<()> {
        self.write_pending_with_recovery("persist").await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        self.drain_pending("flush").await
    }

    async fn drain_pending(&mut self, operation: &str) -> std::io::Result<()> {
        if self.is_deferred() && self.pending_items.is_empty() {
            return Ok(());
        }
        self.write_pending_with_recovery(operation).await
    }

    async fn flush_durable(
        &mut self,
        requested_at: Option<std::time::Instant>,
        ack: &tokio::sync::oneshot::Sender<std::io::Result<()>>,
    ) -> std::io::Result<()> {
        use codex_protocol::timing::observations;
        use std::time::Instant;

        let wait_ns = requested_at.map(|start| start.elapsed().as_nanos());
        let thread = self.thread_id.map(|id| id.to_string()).unwrap_or_default();
        let observation = observations::TerminalSpan::start_durable_rollout(&thread);
        let detail = observations::runtime_async_enabled().then(|| {
            observations::Span::start_queued(
                "rollout_writer_barrier", &thread, "", "writer_barrier",
                serde_json::json!({
                    "store_id": crate::diagnostic_revision::store_id(&self.rollout_path),
                    "admission_and_queue_wait_ns": wait_ns,
                    "pending_items": self.pending_items.len(),
                    "recovering": self.last_logged_error.is_some(),
                }),
            )
        });
        let clock = || detail.as_ref().map(|_| Instant::now());
        #[derive(serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        enum SyncPhase {
            Flush,
            PayloadSync,
            IndexSync,
            NamespaceSync,
        }
        let mut phase = SyncPhase::Flush;
        let mut flush_ns = None;
        let mut payload_ns = None;
        let mut data_ns = None;
        let mut namespace_ns = None;
        let mut payloads = None;
        let mut data = None;
        let result: std::io::Result<()> = async {
            let start = clock();
            let flush = self.flush().await;
            flush_ns = start.map(|start| start.elapsed().as_nanos());
            flush?;

            phase = SyncPhase::PayloadSync;
            let start = clock();
            let sync = crate::payload_artifact::sync_payload_artifacts(&self.rollout_path).await;
            payload_ns = start.map(|start| start.elapsed().as_nanos());
            payloads = Some(sync?);
            if let Some(writer) = self.writer.as_mut() {
                phase = SyncPhase::IndexSync;
                let start = clock();
                let sync = writer.sync_data_unless_covered().await;
                data_ns = start.map(|start| start.elapsed().as_nanos());
                data = Some(sync?);
                if self.namespace_sync_pending {
                    phase = SyncPhase::NamespaceSync;
                    let path = self.rollout_path.clone();
                    let start = clock();
                    let sync = tokio::task::spawn_blocking(move || sync_rollout_namespace(&path)).await;
                    namespace_ns = start.map(|start| start.elapsed().as_nanos());
                    sync.map_err(IoError::other)??;
                    // Failure or cancellation leaves the namespace charged for retry.
                    self.namespace_sync_pending = false;
                }
            }
            Ok(())
        }.await;
        if let Some(detail) = detail {
            let checkpoint = crate::diagnostic_revision::checkpoint(
                result.is_ok(), self.writer.is_some(), data.and_then(|(len, _)| len),
                self.writer.as_ref().and_then(|writer| writer.index_checkpoint.as_ref()),
            );
            detail.finish(if result.is_ok() { "synced" } else { "error" }, serde_json::json!({
                "checkpoint": checkpoint,
                "materialized": !self.is_deferred(),
                "pending_items": self.pending_items.len(),
                "namespace_sync_pending": self.namespace_sync_pending,
                "waiter_closed_before_reply": ack.is_closed(),
                "failed_phase": result.as_ref().err().map(|_| phase),
                "error_kind": result.as_ref().err().map(|error| format!("{:?}", error.kind())),
                "flush_ns": flush_ns,
                "payload_sync_ns": payload_ns,
                "payload_enrollments_covered": payloads.map(|(n, _)| n),
                "payload_body_syncs": payloads.map(|(_, n)| n),
                "index_sync_ns": data_ns,
                "prior_index_sync_covered": data.map(|(_, covered)| covered),
                "namespace_sync_ns": namespace_ns,
                "scope": "ordered_writer_only; namespace_best_effort; not_payload_integrity_or_client_ack",
            }));
        }
        if let Err(error) = result {
            if let Some(observation) = observation {
                observation.fail();
            }
            return Err(error);
        }
        if let Some(observation) = observation {
            observation.finish(
                self.writer.is_some(),
                self.pending_items.len(),
                self.namespace_sync_pending,
            );
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        self.drain_pending("shutdown").await
    }

    async fn write_pending_with_recovery(&mut self, operation: &str) -> std::io::Result<()> {
        if let Some(err) = self.retry_blocked_error.as_ref() {
            return Err(IoError::other(err.clone()));
        }

        let Err(first_err) = self.write_pending_attempt().await else {
            return Ok(());
        };
        if self.retry_blocked_error.is_some() {
            return Err(first_err);
        }
        warn!(target: super::LOG_TARGET, "failed to {operation} rollout writer; reopening and retrying: {first_err}");
        self.write_pending_attempt().await.inspect_err(|second_err| {
            warn!(target: super::LOG_TARGET,
                "retrying rollout writer {operation} failed; first error: \
                 {first_err}; final error: {second_err}"
            );
        })
    }

    async fn write_pending_attempt(&mut self) -> std::io::Result<()> {
        let result = self.write_pending_once().await;
        match &result {
            Ok(()) => self.last_logged_error = None,
            Err(err) if is_unrecoverable_rollout_append_error(err) => self.block_unsafe_retry(err),
            Err(err) => self.enter_recovery_mode(err),
        }
        result
    }

    fn is_deferred(&self) -> bool {
        self.writer.is_none() && self.deferred_log_file_info.is_some()
    }

    fn enter_recovery_mode(&mut self, err: &IoError) {
        if self.retry_blocked_error.is_some() {
            return;
        }
        let message = err.to_string();
        if self.last_logged_error.as_ref() != Some(&message) {
            error!(target: super::LOG_TARGET,
                "rollout writer failed for {}; buffered rollout items will be retried: {err}; \
                 error_kind={:?}; raw_os_error={:?}",
                self.rollout_path.display(),
                err.kind(),
                err.raw_os_error()
            );
        }
        self.last_logged_error = Some(message);
        self.writer = None;
    }

    fn block_unsafe_retry(&mut self, err: &IoError) {
        let message = err.to_string();
        error!(target: super::LOG_TARGET,
            "rollout writer failed for {}; retry is blocked because the last record could not be \
             proven committed or rolled back: {err}",
            self.rollout_path.display()
        );
        self.last_logged_error = Some(message.clone());
        self.retry_blocked_error = Some(message);
        self.writer = None;
    }

    async fn ensure_writer_open(&mut self) -> std::io::Result<()> {
        if self.writer.is_some() {
            return Ok(());
        }

        let path = self
            .deferred_log_file_info
            .as_ref()
            .map(|info| info.path.as_path())
            .unwrap_or(self.rollout_path.as_path());
        let path = path.to_path_buf();
        let writer = if let Some((append_lock, payload_retention)) = &self.residency {
            // Recovery replaces only the data handle. Residency still excludes
            // relocation, and a vanished materialized file must not be recreated.
            let file = tokio::task::spawn_blocking(move || {
                let _write = compression::lock_rollout_for_write_blocking(&path)?;
                let mut file = std::fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&path)?;
                let _ = ensure_rollout_is_newline_terminated(&mut file)?;
                Ok::<_, IoError>(file)
            })
            .await
            .map_err(IoError::other)??;
            JsonlWriter {
                path: self.rollout_path.clone(),
                file: tokio::fs::File::from_std(file),
                settled_end: None,
                synced_end: None,
                index_checkpoint: None,
                _payload_sync_owner: Arc::clone(&self.payload_sync_owner),
                _append_lock: Arc::clone(append_lock),
                _payload_retention: Arc::clone(payload_retention),
            }
        } else {
            tokio::task::spawn_blocking(move || open_log_file(path.as_path()))
                .await
                .map_err(IoError::other)??
                .into_jsonl_writer()
        };
        self.residency = Some((
            Arc::clone(&writer._append_lock),
            Arc::clone(&writer._payload_retention),
        ));
        self.writer = Some(writer);
        self.deferred_log_file_info = None;
        Ok(())
    }

    // Called while holding the write lock through the initial append.
    async fn reconcile_initial_state(&mut self) -> std::io::Result<()> {
        let existing_rollout_state = if self.meta.is_some()
            && let Some(writer) = self.writer.as_ref()
            && writer.file.metadata().await?.len() > 0
        {
            Some(RolloutRecorder::existing_rollout_state(&writer.path).await?)
        } else {
            None
        };
        if let Some((has_session_meta, mut persisted_tool_manifests)) = existing_rollout_state {
            let known_manifests = self.tool_manifests.clone();
            // Rebasing rewrites manifest payloads against the persisted
            // dictionary; each record keeps the capture time it arrived with.
            let mut rebased_items = self.pending_items.clone();
            for captured in &mut rebased_items {
                let Some(RolloutItem::ToolManifest(manifest)) = captured.canonical_item() else {
                    continue;
                };
                let Some(full) = known_manifests.owned_manifest(&manifest.hash) else {
                    continue;
                };
                let rebased = persisted_tool_manifests
                    .encode(manifest.hash.clone(), full)
                    .map_err(IoError::other)?;
                *captured = captured.with_item(RolloutItem::ToolManifest(rebased));
            }
            if has_session_meta {
                self.meta = None;
                self.prepared_meta = None;
            }
            self.pending_items = rebased_items;
            self.tool_manifests = persisted_tool_manifests;
        }
        Ok(())
    }

    async fn session_meta_item_if_needed(&self) -> std::io::Result<Option<CapturedRolloutItem>> {
        let Some(mut session_meta) = self.meta.as_ref().cloned() else {
            return Ok(None);
        };
        if let Some(build) = session_meta.harness_build.as_mut()
            && build.executable_sha256.is_none()
        {
            build.executable_sha256 =
                tokio::task::spawn_blocking(codex_utils_build_info::executable_identity_sha256)
                    .await
                    .ok()
                    .flatten()
                    .map(str::to_owned);
        }
        let git_info = match self.known_repository_context.clone() {
            Some(repository_context) => repository_context.map(|context| context.git_info),
            None if get_git_repo_root(&self.cwd).is_some() => collect_git_info(&self.cwd).await,
            None => None,
        };
        // Session creation predates queued records, even when materialization
        // and Git enrichment happen later.
        let captured_at = OffsetDateTime::parse(
            &session_meta.timestamp,
            &time::format_description::well_known::Rfc3339,
        )
        .map_err(IoError::other)?;
        Ok(Some(CapturedRolloutItem::new(
            RolloutItem::SessionMeta(SessionMetaLine {
                meta: session_meta,
                git: git_info,
            }),
            captured_at,
        )))
    }

    async fn write_pending_once(&mut self) -> std::io::Result<()> {
        // AddItems already flushes a materialized writer. Its following barrier
        // must retain ordering and error checks, but has no append transaction
        // to serialize when neither records nor the initial header remain.
        // Keep recovery/opening and durable sync on their existing paths.
        if self.writer.is_some() && self.meta.is_none() && self.pending_items.is_empty() {
            return Ok(());
        }
        self.ensure_writer_open().await?;
        // Enrich once outside the byte-write lock. Reconciliation can still
        // discard this candidate if another append already published metadata.
        if self.meta.is_some() && self.prepared_meta.is_none() {
            self.prepared_meta = self.session_meta_item_if_needed().await?;
        }
        let path = self.rollout_path.clone();
        let write_lock = tokio::task::spawn_blocking(move || {
            compression::lock_rollout_for_write_blocking(&path)
        })
        .await
        .map_err(IoError::other)??;
        self.reconcile_initial_state().await?;
        let writing_meta = self.prepared_meta.is_some();
        let Some(writer) = self.writer.as_mut() else {
            return Err(IoError::other("rollout writer is not open"));
        };
        // Only the immediately preceding committed prefix authorizes delta
        // compaction. Independent append owners invalidate our private cache.
        let prefix_len = writer.file.metadata().await?.len();
        let mut last_settings = if self.settings_prefix_len == Some(prefix_len) {
            self.last_settings.clone()
        } else {
            None
        };
        let mut compacted = Vec::with_capacity(self.pending_items.len());
        for captured in &self.pending_items {
            if let Some(RolloutItem::EventMsg(
                codex_protocol::protocol::EventMsg::ThreadSettingsApplied(settings),
            )) = captured.canonical_item()
            {
                let value = serde_json::to_value(settings).map_err(IoError::other)?;
                if last_settings.as_ref() == Some(&value) {
                    continue;
                }
                let mut settings = settings.clone();
                if last_settings.as_ref().is_some_and(|previous| {
                    previous["thread_settings"].get("developer_instructions")
                        == value["thread_settings"].get("developer_instructions")
                }) {
                    settings.thread_settings.developer_instructions = None;
                }
                last_settings = Some(value);
                compacted.push(Cow::Owned(captured.with_item(RolloutItem::EventMsg(
                    codex_protocol::protocol::EventMsg::ThreadSettingsApplied(settings),
                ))));
            } else {
                compacted.push(Cow::Borrowed(captured));
            }
        }
        let items = self.prepared_meta
            .iter()
            .chain(compacted.iter().map(AsRef::as_ref))
            .collect::<Vec<_>>();
        if items.is_empty() {
            drop(items);
            drop(compacted);
            self.pending_items.clear();
            return Ok(());
        }
        let committed_end = writer
            .write_rollout_items_locked(&items, &write_lock, Some(prefix_len))
            .await?;
        // End the borrowed write view before releasing the retained originals.
        drop(items);
        drop(compacted);
        self.last_settings = last_settings;
        self.settings_prefix_len = Some(committed_end);
        if writing_meta {
            self.meta = None;
            self.prepared_meta = None;
        }
        self.pending_items.clear();
        Ok(())
    }
}

pub(super) enum WriterExit<'a> {
    Shutdown,
    Discard,
    MaintenanceCommit,
    ChannelDrained,
    Error(&'a IoError),
}

impl WriterExit<'_> {
    // A shutdown acknowledgement can immediately trigger process-wide journal
    // drain. Enqueue the disposition before publishing any terminal signal.
    pub(super) fn finish(self, lifecycle: &mut Option<codex_protocol::timing::observations::Span>) {
        let Some(span) = lifecycle.take() else {
            return;
        };
        let reason = match self {
            Self::Shutdown => "shutdown",
            Self::Discard => "discard",
            Self::MaintenanceCommit => "maintenance_commit",
            Self::ChannelDrained => "channel_drained",
            Self::Error(error) => {
                span.finish("error", serde_json::json!({
                    "error_kind": format!("{:?}", error.kind()),
                }));
                return;
            }
        };
        span.finish(reason, serde_json::Value::Null);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn rollout_writer(
    writer: Option<JsonlWriter>,
    deferred_log_file_info: Option<LogFileInfo>,
    rx: &mut mpsc::Receiver<RolloutCmd>,
    meta: Option<SessionMeta>,
    cwd: PathBuf,
    known_repository_context: Option<Option<RepositoryContext>>,
    rollout_path: PathBuf,
    thread_id: Option<ThreadId>,
    tool_manifests: crate::ToolManifestDictionary,
    writer_task: Arc<RolloutWriterTask>,
    lifecycle: &mut Option<codex_protocol::timing::observations::Span>,
) -> Result<(), Arc<IoError>> {
    let mut state = RolloutWriterState::new(
        writer,
        deferred_log_file_info,
        meta,
        cwd,
        known_repository_context,
        rollout_path,
        thread_id,
        tool_manifests,
    );

    // Only adjacent, immediately ready additions may share an append. Bound
    // each drain so producers cannot postpone incremental persistence forever.
    let mut next_command = None;
    loop {
        let cmd = match next_command.take() {
            Some(cmd) => cmd,
            None => match rx.recv().await {
                Some(cmd) => cmd,
                None => break,
            },
        };
        match cmd {
            RolloutCmd::AddItems { items } => {
                state.add_items(items);
                for _ in 1..32 {
                    match rx.try_recv() {
                        Ok(RolloutCmd::AddItems { items }) => state.add_items(items),
                        Ok(barrier) => {
                            next_command = Some(barrier);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                state.flush_if_materialized().await;
            }
            RolloutCmd::Persist { ack } => {
                let _ = ack.send(state.persist().await);
            }
            RolloutCmd::Flush { ack, durable, requested_at } => {
                let result = if durable {
                    state.flush_durable(requested_at, &ack).await
                } else {
                    state.flush().await
                };
                let _ = ack.send(result);
            }
            RolloutCmd::Shutdown { ack } => match state.shutdown().await {
                Ok(()) => {
                    drop(state);
                    WriterExit::Shutdown.finish(lifecycle);
                    writer_task.finish_shutdown(true);
                    writer_task.shutdown_confirmed.store(true, Ordering::Release);
                    let _ = ack.send(Ok(()));
                    return Ok(());
                }
                Err(err) => {
                    writer_task.finish_shutdown(false);
                    let _ = ack.send(Err(err));
                }
            },
            RolloutCmd::Discard { ack } => {
                // Release pending payload permits and the file before acknowledging.
                // In particular, do not fall through to the channel-close drain.
                drop(state);
                WriterExit::Discard.finish(lifecycle);
                writer_task.finish_shutdown(true);
                let _ = ack.send(());
                return Ok(());
            }
            RolloutCmd::Maintenance {
                ack,
                decision,
                preserve_bytes,
                publication_order: _publication_order,
            } => {
                let materialized = !state.is_deferred();
                if !preserve_bytes && materialized && let Err(error) = state.flush().await {
                    if state.retry_blocked_error.is_some() {
                        let error = Arc::new(error);
                        WriterExit::Error(&error).finish(lifecycle);
                        writer_task.mark_failed(Arc::clone(&error));
                        let _ = ack.send(Err(share_io_error(&error)));
                        return Err(error);
                    }
                    let _ = ack.send(Err(error));
                    continue;
                }
                // Keep lazy records, dictionaries and metadata in this owner.
                state.writer.take();
                state.residency.take();
                let _ = ack.send(Ok(()));
                match decision.await.unwrap_or(MaintenanceDecision::Resume) {
                    MaintenanceDecision::Commit => {
                        drop(state);
                        WriterExit::MaintenanceCommit.finish(lifecycle);
                        writer_task.finish_shutdown(true);
                        return Ok(());
                    }
                    MaintenanceDecision::RestoreFailed(error) => return Err(error),
                    MaintenanceDecision::Resume if materialized => {
                        // Restore must have succeeded: never create an empty rollout.
                        let writer = if preserve_bytes {
                            // Do not parse or repair the checkpoint's unowned tail.
                            // Keep the retained writer state and lossless representation
                            // handling, even if compression ran while it was paused.
                            let path = state.rollout_path.clone();
                            tokio::task::spawn_blocking(move || {
                                open_log_file_with_options(
                                    &path,
                                    /*create*/ false,
                                    /*repair_tail*/ false,
                                )
                            })
                            .await
                            .map_err(IoError::other)??
                            .1
                            .into_jsonl_writer()
                        } else {
                            open_rollout_for_append(&state.rollout_path).await?.1
                        };
                        state.residency = Some((
                            Arc::clone(&writer._append_lock),
                            Arc::clone(&writer._payload_retention),
                        ));
                        // Restore or rematerialization may have changed the directory entry.
                        state.namespace_sync_pending = true;
                        state.writer = Some(writer);
                    }
                    MaintenanceDecision::Resume => {}
                }
            }
        }
        if let Some(message) = state.retry_blocked_error.as_ref() {
            let pending_records = state.pending_items.len();
            let err = Arc::new(IoError::other(format!(
                "{message}; {pending_records} buffered rollout records could not be confirmed persisted"
            )));
            error!(target: super::LOG_TARGET, pending_records, path = %state.rollout_path.display(), "rollout writer stopped with unconfirmed buffered records");
            // Batching may already have removed a pending barrier from rx.
            WriterExit::Error(&err).finish(lifecycle);
            writer_task.mark_failed(Arc::clone(&err));
            return Err(err);
        }
    }

    // Closing the last sender still must finish writes for accepted records.
    state.shutdown().await?;
    drop(state);
    WriterExit::ChannelDrained.finish(lifecycle);
    writer_task.finish_shutdown(true);
    writer_task.shutdown_confirmed.store(true, Ordering::Release);
    Ok(())
}
